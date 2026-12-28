> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Relay

Relay is a personal fork of [Zed](https://github.com/zed-industries/zed) for working with multiple coding agents in one editor. Version 0.1 adds **Agent Hub** to the existing Agent Panel.

## Run Relay

Follow the upstream build prerequisites for [macOS](./docs/src/development/macos.md), [Linux](./docs/src/development/linux.md) or [Windows](./docs/src/development/windows.md). From the repository root, run

```sh
cargo run --locked -p zed --bin relay
```

On macOS, you can compile Metal shaders at runtime with `cargo run --locked -p zed --bin relay --features gpui_platform/runtime_shaders`. For a local development app with an embedded CLI and assets, run `./script/bundle-relay-dev` and open `target/debug/Relay Dev.app`.

Relay has its own user settings and data directories. On macOS they are `~/.config/relay` and `~/Library/Application Support/Relay`. The project-level `.zed` configuration, Rust package name `zed` and upstream compatibility version are preserved. Relay does not poll for Zed updates.

## Use Agent Hub

1. Open a project folder and choose **View → Agent Hub** or run **agent: open agent hub** from the command palette.
2. Select a provider. A download icon opens its entry in the [ACP Registry](https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json). Review the adapter before installing it, then click the plus button and follow the provider’s sign-in instructions. Each service uses its own account, permissions and billing.
3. Send a message, then start a second thread while the first runs. Each row shows the provider, thread title, current state and latest text or pending request. Select a row to read its transcript and reply. Messages go only to the selected conversation. The stop button cancels only that thread.
4. Click **Inbox** to filter for conversations waiting for approval, an answer or sign-in. Select a row to inspect the full request and choose from the actions offered by that agent. The counter counts conversations. If another request remains, the conversation stays in the inbox.

| Agent Hub | Registry entry | ID |
| --- | --- | --- |
| Codex | Codex | `codex-acp` |
| Claude Code | Claude Agent | `claude-acp` |
| Antigravity | Google Antigravity | `antigravity-acp` |

The hub lists live and recently retained conversations for the current project. Older saved sessions remain in the editor’s thread history when supported by the adapter. It does not attach to sessions running in separate apps or terminals. Only requests the adapter exposes over ACP can appear in the inbox. Agents working in the same checkout can edit the same files. Use separate worktrees for independent changes.

To run the focused tests with simulated ACP agents, use `cargo test --locked -p agent_ui agent_hub`. These tests require no provider credentials.

### Upstream

Relay is maintained independently of Zed Industries. See [Zed](https://zed.dev) and its [contribution guide](./CONTRIBUTING.md) for the original project.

### Licensing

Zed source code is licensed primarily under GPL-3.0-or-later, with Apache-2.0 components where marked.

License information for third party dependencies must be correctly provided for CI to pass.

We use [`cargo-about`](https://github.com/EmbarkStudios/cargo-about) to automatically comply with open source licenses. If CI is failing, check the following:

- Is it showing a `no license specified` error for a crate you've created? If so, add `publish = false` under `[package]` in your crate's Cargo.toml.
- Is the error `failed to satisfy license requirements` for a dependency? If so, first determine what license the project has and whether this system is sufficient to comply with this license's requirements. If you're unsure, ask a lawyer. Once you've verified that this system is acceptable add the license's SPDX identifier to the `accepted` array in `script/licenses/zed-licenses.toml`.
- Is `cargo-about` unable to find the license for a dependency? If so, add a clarification field at the end of `script/licenses/zed-licenses.toml`, as specified in the [cargo-about book](https://embarkstudios.github.io/cargo-about/cli/generate/config.html#crate-configuration).

## Upstream sponsorship

Zed is developed by **Zed Industries, Inc.**, a for-profit company.

If you’d like to financially support the project, you can do so via GitHub Sponsors.
Sponsorships go directly to Zed Industries and are used as general company revenue.
There are no perks or entitlements associated with sponsorship.
