use anyhow::{Context as _, Result, ensure};
use editor::Editor;
use gpui::{Entity, WeakEntity};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use ui::prelude::*;

use super::{
    agent_hub::PROVIDERS,
    agent_task::{AgentTask, input, progress},
    task_store::Progress,
};
use crate::ConversationView;

const MILLION: u64 = 1_000_000;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Budget {
    tokens: Option<u64>,
    micros: Option<u64>,
    seconds: Option<u64>,
    rates: BTreeMap<String, u64>,
}

fn positive(text: &str, name: &str) -> Result<Option<u64>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let value = text
        .parse::<u64>()
        .with_context(|| format!("Enter a positive whole number for {name}"))?;
    ensure!(value > 0, "{name} must be positive or blank");
    Ok(Some(value))
}

fn currency(text: &str) -> Result<Option<u64>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    ensure!(
        !whole.is_empty() || !fraction.is_empty(),
        "Enter an amount in USD"
    );
    ensure!(
        fraction.len() <= 6
            && whole
                .bytes()
                .chain(fraction.bytes())
                .all(|byte| byte.is_ascii_digit()),
        "Use USD with up to six decimal places"
    );
    let amount = format!("0{whole}{fraction:0<6}")
        .parse::<u64>()
        .context("Amount too large")?;
    ensure!(amount > 0, "Use a positive amount or leave it blank");
    Ok(Some(amount))
}

fn amount(micros: u64) -> String {
    let mut digits = format!("{:06}", micros % MILLION);
    while digits.len() > 2 && digits.ends_with('0') {
        digits.pop();
    }
    format!("{}.{}", micros / MILLION, digits)
}

fn duration(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds >= 3600 {
        format!(
            "{}h {:02}m {:02}s",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else if seconds >= 60 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else if ms > 0 && ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{seconds}s")
    }
}

impl Budget {
    pub fn limited(&self) -> bool {
        self.tokens.is_some() || self.seconds.is_some() || self.micros.is_some()
    }

    pub fn label(&self) -> String {
        let mut limits = Vec::new();
        if let Some(tokens) = self.tokens {
            limits.push(if tokens == 1 {
                "1 token".into()
            } else {
                format!("{tokens} tokens")
            });
        }
        if let Some(micros) = self.micros {
            limits.push(format!("USD {}", amount(micros)));
        }
        if let Some(seconds) = self.seconds {
            limits.push(format!("{seconds}s agent time"));
        }
        if limits.is_empty() {
            "No limit".to_string()
        } else {
            limits.join("  ·  ")
        }
    }

    pub fn check(&self, total: &Totals) -> Result<()> {
        if let Some(limit) = self.tokens {
            ensure!(total.tokens < limit, "Token budget reached ({limit})");
            ensure!(
                !total.unmetered_tokens,
                "An agent did not report tokens. The token budget cannot be verified."
            );
        }
        if let Some(limit) = self.micros {
            ensure!(
                total.usd() < limit,
                "USD budget reached ({})",
                amount(limit)
            );
            ensure!(
                !total.unmetered_cost,
                "An agent did not report a USD cost. Set a rate or use a time budget."
            );
        }
        if let Some(limit) = self.seconds {
            ensure!(
                total.milliseconds / 1000 < limit,
                "Agent time budget reached ({limit}s)"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Stage {
    Plan,
    Revise,
    Diagnose,
    Work { index: usize, attempt: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Charge {
    unit: String,
    micros: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Run {
    pub provider: String,
    pub stage: Stage,
    started: i64,
    milliseconds: u64,
    pub finished: bool,
    #[serde(default)]
    cancel_requested: bool,
    tokens: Option<u64>,
    context: Option<u64>,
    charge: Option<Charge>,
    #[serde(skip)]
    pub view: Option<WeakEntity<ConversationView>>,
    #[serde(skip)]
    resumed: Option<(i64, u64)>,
}

impl Run {
    pub fn new(provider: &str, stage: Stage) -> Self {
        Self {
            provider: provider.to_owned(),
            stage,
            started: now(),
            milliseconds: 0,
            finished: false,
            cancel_requested: false,
            tokens: None,
            context: None,
            charge: None,
            view: None,
            resumed: None,
        }
    }

    pub fn live_view(&self) -> Option<Entity<ConversationView>> {
        self.view.as_ref()?.upgrade()
    }

    pub fn refresh(&mut self, cx: &App) -> bool {
        let previous = self.clone();
        let view = self.live_view();
        let view = view.as_ref().map(|view| view.read(cx));
        let done = view.is_none_or(|view| progress(view, cx) != Progress::Running);
        self.sample(view, done, cx);
        previous != *self
    }

    pub fn sample(&mut self, view: Option<&ConversationView>, done: bool, cx: &App) {
        if let Some(thread) = view.and_then(|view| view.root_thread(cx)) {
            let thread = thread.read(cx);
            self.tokens = thread.metered_tokens(cx).or(self.tokens);
            self.context = thread.token_usage().and_then(|usage| usage.used_tokens);
            if let Some(cost) = thread.cost()
                && cost.amount.is_finite()
                && cost.amount >= 0.
                && !cost.currency.is_empty()
            {
                self.charge = Some(Charge {
                    unit: cost.currency.to_ascii_uppercase(),
                    micros: (cost.amount * MILLION as f64).round() as u64,
                });
            }
        }
        self.update_time(now(), done);
    }

    fn update_time(&mut self, timestamp: i64, done: bool) {
        // A later message in a retained thread must not charge the idle gap.
        if self.finished && !done {
            self.cancel_requested = false;
            self.resumed = Some((timestamp, self.milliseconds));
        }
        if !self.finished || !done {
            let (start, prior) = self.resumed.unwrap_or((self.started, 0));
            let elapsed = timestamp.saturating_sub(start).max(0) as u64;
            let interval = if done {
                elapsed.max(1)
            } else {
                elapsed / 1000 * 1000
            };
            self.milliseconds = self.milliseconds.max(prior.saturating_add(interval));
        }
        if done {
            self.resumed = None;
        }
        self.finished = done;
    }

    fn estimate(&self, budget: &Budget) -> Option<u64> {
        let rate = *budget.rates.get(&self.provider)?;
        let micros = (self.tokens? as u128 * rate as u128).div_ceil(MILLION as u128);
        Some(micros.min(u64::MAX as u128) as u64)
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Ledger {
    pub budget: Budget,
    pub runs: Vec<Run>,
    pub started: Option<i64>,
    pub updated: Option<i64>,
}

impl Ledger {
    pub fn details(&self) -> impl IntoElement {
        v_flex()
            .gap_1()
            .child(
                Label::new(format!(
                    "Elapsed {}  ·  Agent time {}",
                    self.elapsed(),
                    self.total().label()
                ))
                .size(LabelSize::Small),
            )
            .child(
                Label::new(format!("Budget  ·  {}", self.budget.label()))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .children(self.runs.iter().map(|run| {
                let provider = PROVIDERS
                    .into_iter()
                    .find(|(id, _)| *id == run.provider)
                    .map(|(_, name)| name)
                    .unwrap_or(&run.provider);
                let stage = match run.stage {
                    Stage::Plan => "Planning".to_string(),
                    Stage::Revise => "Replanning".to_string(),
                    Stage::Diagnose => "Diagnosis".to_string(),
                    Stage::Work { index, attempt } => format!(
                        "Assignment {}  ·  Attempt {attempt}",
                        index.saturating_add(1)
                    ),
                };
                let mut totals = Totals::default();
                totals.add(run, &self.budget);
                Label::new(format!("{provider}  ·  {stage}  ·  {}", totals.label()))
                    .size(LabelSize::Small)
                    .color(Color::Muted)
            }))
    }

    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    pub fn refresh(&mut self, cx: &App) -> bool {
        let mut changed = false;
        for run in &mut self.runs {
            if run.view.is_some() {
                changed |= run.refresh(cx);
            }
        }
        changed
    }

    pub fn attach(&mut self, index: usize, attempt: u32, view: &Entity<ConversationView>) {
        let stage = Stage::Work { index, attempt };
        if let Some(run) = self.runs.iter_mut().rev().find(|run| run.stage == stage) {
            run.view = Some(view.downgrade());
        }
    }

    pub fn cancel_active(&mut self, cx: &mut App) {
        for run in &mut self.runs {
            if !run.finished
                && !run.cancel_requested
                && let Some(view) = run.live_view()
            {
                run.cancel_requested = true;
                view.update(cx, |view, cx| view.cancel_task_turn(cx));
            }
        }
    }

    pub fn attempt_progress(&self, index: usize, attempt: u32, observed: Progress) -> Progress {
        // A cancelled connection reports a load error. Treating it as a failure
        // would let the retry timer submit the prompt after a budget increase.
        if observed != Progress::Running
            && self
                .runs
                .iter()
                .rev()
                .any(|run| run.cancel_requested && run.stage == Stage::Work { index, attempt })
        {
            return Progress::Stopped;
        }
        observed
    }

    pub fn interrupted(&mut self) {
        for run in &mut self.runs {
            run.finished = true;
            run.resumed = None;
        }
    }

    pub fn mark(&mut self) {
        let time = now();
        self.started.get_or_insert(time);
        self.updated = Some(time);
    }

    pub fn elapsed(&self) -> String {
        match self.started.zip(self.updated) {
            Some((start, end)) => duration(end.saturating_sub(start).max(0) as u64),
            None => "—".into(),
        }
    }

    pub fn total(&self) -> Totals {
        self.select(|_| true)
    }

    pub fn select(&self, include: impl Fn(&Run) -> bool) -> Totals {
        let mut total = Totals::default();
        for run in &self.runs {
            if include(run) {
                total.add(run, &self.budget);
            }
        }
        total
    }

    pub fn role(&self, index: usize) -> String {
        self.select(|run| matches!(run.stage, Stage::Work { index: role, .. } if role == index))
            .label()
    }

    pub fn check(&self, peers: &Totals) -> Result<()> {
        let mut total = self.total();
        total.combine(peers);
        self.budget.check(&total)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Totals {
    runs: usize,
    milliseconds: u64,
    tokens: u64,
    with_tokens: usize,
    with_cost: usize,
    reported: BTreeMap<String, u64>,
    estimated: Option<u64>,
    unmetered_cost: bool,
    unmetered_tokens: bool,
    context: Option<u64>,
}

impl Totals {
    fn add(&mut self, run: &Run, budget: &Budget) {
        self.runs += 1;
        self.context = run.context;
        self.milliseconds = self.milliseconds.saturating_add(run.milliseconds);
        if let Some(tokens) = run.tokens {
            self.tokens = self.tokens.saturating_add(tokens);
            self.with_tokens += 1;
        } else if run.finished {
            self.unmetered_tokens = true;
        }
        if let Some(charge) = &run.charge {
            let sum = self.reported.entry(charge.unit.clone()).or_default();
            *sum = sum.saturating_add(charge.micros);
            self.with_cost += 1;
            self.unmetered_cost |= charge.unit != "USD" && run.finished;
        } else if let Some(micros) = run.estimate(budget) {
            self.estimated = Some(self.estimated.unwrap_or_default().saturating_add(micros));
            self.with_cost += 1;
        } else if run.finished {
            self.unmetered_cost = true;
        }
    }

    pub fn combine(&mut self, other: &Self) {
        self.runs += other.runs;
        self.milliseconds = self.milliseconds.saturating_add(other.milliseconds);
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.with_tokens += other.with_tokens;
        self.with_cost += other.with_cost;
        self.unmetered_cost |= other.unmetered_cost;
        self.unmetered_tokens |= other.unmetered_tokens;
        if let Some(value) = other.estimated {
            self.estimated = Some(self.estimated.unwrap_or_default().saturating_add(value));
        }
        if other.runs != 0 {
            self.context = other.context;
        }
        for (unit, micros) in &other.reported {
            let sum = self.reported.entry(unit.clone()).or_default();
            *sum = sum.saturating_add(*micros);
        }
    }

    pub fn empty(&self) -> bool {
        self.runs == 0
    }

    fn usd(&self) -> u64 {
        self.reported
            .get("USD")
            .copied()
            .unwrap_or_default()
            .saturating_add(self.estimated.unwrap_or_default())
    }

    pub fn label(&self) -> String {
        if self.empty() {
            return "—".into();
        }
        let partial = |count| if count < self.runs { " (partial)" } else { "" };
        let tokens = if self.with_tokens == 0 {
            "Tokens —".to_string()
        } else {
            let unit = if self.tokens == 1 { "token" } else { "tokens" };
            format!("{} {unit}{}", self.tokens, partial(self.with_tokens))
        };
        let context = if self.runs == 1 && self.with_tokens == 0 {
            self.context
                .filter(|value| *value > 0)
                .map(|value| format!("  ·  {value} in context"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let mut costs = self
            .reported
            .iter()
            .map(|(unit, micros)| format!("{unit} {}", amount(*micros)))
            .collect::<Vec<_>>();
        if let Some(estimate) = self.estimated {
            costs.push(format!("≈ USD {} est.", amount(estimate)));
        }
        let cost = if costs.is_empty() {
            "Cost —".to_string()
        } else {
            format!("{}{}", costs.join(" + "), partial(self.with_cost))
        };
        format!(
            "{}  ·  {tokens}{context}  ·  {cost}",
            duration(self.milliseconds)
        )
    }
}

pub(super) struct BudgetFields {
    tokens: Entity<Editor>,
    dollars: Entity<Editor>,
    seconds: Entity<Editor>,
    rates: Vec<(&'static str, &'static str, Entity<Editor>)>,
    pub visible: bool,
}

impl BudgetFields {
    pub fn load(&mut self, budget: &Budget, window: &mut Window, cx: &mut App) {
        let mut set = |field: &Entity<Editor>, value: Option<String>| {
            field.update(cx, |field, cx| {
                field.set_text(value.unwrap_or_default(), window, cx)
            });
        };
        set(&self.tokens, budget.tokens.map(|value| value.to_string()));
        set(&self.dollars, budget.micros.map(amount));
        set(&self.seconds, budget.seconds.map(|value| value.to_string()));
        for (id, _, field) in &self.rates {
            set(field, budget.rates.get(*id).copied().map(amount));
        }
        self.visible = false;
    }

    pub fn summary(&self, cx: &App) -> impl IntoElement {
        let label = self
            .read(cx)
            .map(|budget| budget.label())
            .unwrap_or_else(|error| error.to_string());
        Label::new(label).size(LabelSize::Small).color(Color::Muted)
    }

    pub fn new(window: &mut Window, cx: &mut App) -> Self {
        Self {
            tokens: input("Unlimited", 1, window, cx),
            dollars: input("Unlimited", 1, window, cx),
            seconds: input("Unlimited", 1, window, cx),
            rates: PROVIDERS
                .into_iter()
                .map(|(id, name)| (id, name, input("No estimate", 1, window, cx)))
                .collect(),
            visible: false,
        }
    }

    pub fn lock(&self, locked: bool, cx: &mut App) {
        for field in [&self.tokens, &self.dollars, &self.seconds]
            .into_iter()
            .chain(self.rates.iter().map(|(_, _, field)| field))
        {
            field.update(cx, |field, _| field.set_read_only(locked));
        }
    }

    pub fn read(&self, cx: &App) -> Result<Budget> {
        let mut rates = BTreeMap::new();
        for (id, _, field) in &self.rates {
            if let Some(rate) = currency(&field.read(cx).text(cx))? {
                rates.insert(id.to_string(), rate);
            }
        }
        Ok(Budget {
            tokens: positive(&self.tokens.read(cx).text(cx), "tokens")?,
            micros: currency(&self.dollars.read(cx).text(cx))?,
            seconds: positive(&self.seconds.read(cx).text(cx), "agent seconds")?,
            rates,
        })
    }

    pub fn render(&self, cx: &App) -> impl IntoElement {
        let field = |name: &str, editor: &Entity<Editor>| {
            v_flex()
                .flex_1()
                .min_w(px(110.))
                .gap_1()
                .child(Label::new(name.to_string()).size(LabelSize::Small))
                .child(AgentTask::field(editor, cx))
        };
        let limits = h_flex()
            .gap_2()
            .flex_wrap()
            .child(field("Token limit", &self.tokens))
            .child(field("USD limit", &self.dollars))
            .child(field("Agent seconds", &self.seconds));
        let rates = h_flex().gap_2().flex_wrap().children(
            self.rates
                .iter()
                .map(|(_, name, editor)| field(name, editor)),
        );
        let rate_hint = "Optional blended rates · USD per million tokens, used only when the agent reports tokens without a cost.";
        let limit_hint = "Blank limits are unlimited. Agent time adds concurrent sessions and approval waits. Relay requests cancellation at a limit and blocks new calls if final usage is missing. Delayed reports and parallel calls can exceed the budget.";
        v_flex()
            .gap_2()
            .child(limits)
            .child(
                Label::new(rate_hint)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(rates)
            .child(
                Label::new(limit_hint)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_accept_exact_usd_and_positive_integers_only() -> Result<()> {
        assert_eq!(currency("  ")?, None);
        assert_eq!(currency(".000001")?, Some(1));
        assert_eq!(currency("2.125")?, Some(2_125_000));
        assert_eq!(amount(3_010_000), "3.01");
        assert_eq!(amount(50), "0.00005");
        for invalid in ["0", "NaN", "-5", "1.1234567", "1e3", ".", "18446744073710"] {
            assert!(currency(invalid).is_err());
        }
        for invalid in ["0", "1.1", "-1", "18446744073709551616"] {
            assert!(positive(invalid, "tokens").is_err());
        }
        Ok(())
    }

    #[test]
    fn reported_charge_replaces_estimate_and_retries_count_separately() -> Result<()> {
        let mut usage = Ledger::default();
        usage.budget.rates.insert("codex-acp".into(), 2_500_000);
        usage.budget.micros = Some(5001);
        let mut run = Run::new(
            "codex-acp",
            Stage::Work {
                index: 0,
                attempt: 1,
            },
        );
        run.tokens = Some(1001);
        run.milliseconds = 1200;
        run.finished = true;
        assert_eq!(run.estimate(&usage.budget), Some(2503));
        run.charge = Some(Charge {
            unit: "USD".into(),
            micros: 2501,
        });
        usage.runs.push(run.clone());
        usage.check(&Totals::default())?;
        run.stage = Stage::Work {
            index: 0,
            attempt: 2,
        };
        run.charge = None;
        run.tokens = Some(1000);
        usage.runs.push(run);
        let total = usage.total();
        assert_eq!(total.usd(), 5001);
        assert_eq!(total.tokens, 2001);
        assert_eq!(total.milliseconds, 2400);
        assert!(usage.check(&Totals::default()).is_err());
        assert!(usage.role(0).contains("USD 0.002501 + ≈ USD 0.0025 est."));
        assert_eq!(usage.role(1), "—");
        assert_eq!(
            usage,
            serde_json::from_str(&serde_json::to_string(&usage)?)?
        );
        Ok(())
    }

    #[test]
    fn missing_usage_blocks_only_affected_limits_after_completion() -> Result<()> {
        let mut budget = Budget {
            tokens: Some(100),
            micros: Some(1000),
            ..Default::default()
        };
        let mut run = Run::new("antigravity-acp", Stage::Plan);
        run.context = Some(4800);
        let mut live = Totals::default();
        live.add(&run, &budget);
        assert!(live.label().contains("Tokens —  ·  4800 in context"));
        budget.check(&live)?;
        run.finished = true;
        let mut total = Totals::default();
        total.add(&run, &budget);
        assert!(budget.check(&total).is_err());
        budget.tokens = None;
        assert!(budget.check(&total).is_err());
        budget.micros = None;
        budget.seconds = Some(1);
        budget.check(&total)?;
        run.milliseconds = 1000;
        run.tokens = Some(42);
        run.charge = Some(Charge {
            unit: "EUR".into(),
            micros: 20_000,
        });
        total.add(&run, &budget);
        assert!(total.label().contains("42 tokens (partial)"));
        assert!(total.label().contains("EUR 0.02 (partial)"));
        assert_eq!(total.usd(), 0);
        assert!(budget.check(&total).is_err());
        Ok(())
    }

    #[gpui::test]
    async fn relay_usage_refreshes_a_retained_diagnosis_after_a_follow_up(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::{
            agent_panel::tests::setup_visible_panel,
            test_support::{
                active_session_id, active_thread_id, open_thread_with_custom_connection,
                send_message,
            },
        };
        use agent_client_protocol::v1::schema as acp;
        let (panel, mut cx) = setup_visible_panel(cx).await;
        let connection = acp_thread::StubAgentConnection::new().with_agent_id("codex-acp".into());
        open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
        let mut ledger = Ledger::default();
        for (tokens, total) in [(24, 24), (13, 37)] {
            send_message(&panel, &mut cx);
            let session = active_session_id(&panel, &cx);
            let id = active_thread_id(&panel, &cx);
            if ledger.runs.is_empty() {
                let mut run = Run::new("codex-acp", Stage::Diagnose);
                run.view = Some(panel.read_with(&cx, |panel, cx| {
                    panel
                        .conversation_view_for_id(&id, cx)
                        .expect("active conversation")
                        .downgrade()
                }));
                ledger.runs.push(run);
            }
            cx.update(|_, cx| {
                ledger.refresh(cx);
                assert!(ledger.runs.iter().all(|run| !run.finished));
                connection.send_update(
                    session.clone(),
                    acp::SessionUpdate::TokenUsage(acp::TokenUsage::new(acp::Usage::new(tokens))),
                    cx,
                );
            });
            connection.end_turn(session, acp::StopReason::EndTurn);
            cx.run_until_parked();
            cx.update(|_, cx| {
                assert!(ledger.refresh(cx));
                assert!(ledger.runs.iter().all(|run| run.finished));
                assert_eq!(ledger.total().tokens, total);
                assert!(!ledger.refresh(cx));
            });
        }
    }

    #[test]
    fn a_budget_cancellation_suppresses_automatic_retries_only_for_that_attempt() -> Result<()> {
        let mut run = Run::new(
            "codex-acp",
            Stage::Work {
                index: 1,
                attempt: 2,
            },
        );
        run.cancel_requested = true;
        run.finished = true;
        let mut ledger = Ledger::default();
        ledger.runs.push(run);
        let saved: Ledger = serde_json::from_str(&serde_json::to_string(&ledger)?)?;
        for observed in [Progress::Failed, Progress::Done] {
            assert_eq!(saved.attempt_progress(1, 2, observed), Progress::Stopped);
            assert_eq!(saved.attempt_progress(1, 3, observed), observed);
            assert_eq!(saved.attempt_progress(0, 2, observed), observed);
        }
        assert_eq!(
            saved.attempt_progress(1, 2, Progress::Running),
            Progress::Running
        );
        Ok(())
    }

    #[test]
    fn continued_diagnosis_excludes_idle_time_and_retains_the_first_timestamp() {
        let mut run = Run::new("codex-acp", Stage::Diagnose);
        let start = run.started;
        run.update_time(start + 1280, true);
        run.update_time(start + 60_000, true);
        assert_eq!(run.milliseconds, 1280);
        run.update_time(start + 70_000, false);
        run.update_time(start + 71_500, false);
        assert_eq!(run.milliseconds, 2280);
        run.update_time(start + 71_600, true);
        assert_eq!(run.milliseconds, 2880);
        assert_eq!(run.started, start);
    }

    #[test]
    fn parallel_sessions_add_agent_time_and_keep_providers_separate() -> Result<()> {
        let mut usage = Ledger::default();
        usage.budget.seconds = Some(3);
        for id in ["codex-acp", "claude-acp"] {
            let mut run = Run::new(id, Stage::Diagnose);
            run.milliseconds = 1500;
            run.tokens = Some(7);
            usage.runs.push(run);
        }
        let single = usage.select(|run| run.provider == "claude-acp");
        assert_eq!(single.tokens, 7);
        usage.budget.check(&single)?;
        assert!(usage.check(&Totals::default()).is_err());
        assert_eq!(usage.total().tokens, 14);
        assert!(
            usage
                .budget
                .check(&Totals {
                    milliseconds: 2999,
                    ..Default::default()
                })
                .is_ok()
        );
        Ok(())
    }
}
