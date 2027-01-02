<h1 align="center">
  <img src="assets/readme/flight.svg" alt="FastUse — Browser and desktop automation" width="100%">
</h1>

<p align="center">
  <a href="#quickstart"><strong>Quickstart</strong></a> &nbsp;·&nbsp;
  <a href="#examples">Examples</a> &nbsp;·&nbsp;
  <a href="#performance">Speed</a> &nbsp;·&nbsp;
  <a href="#permissions">Permissions</a>
</p>

**Use one AI agent across browser tabs and desktop apps.** FastUse is a local Model Context Protocol (MCP) server for Windows and macOS, built in Rust.

> Read the latest FastUse release notes on GitHub and draft an upgrade checklist in my open editor. Leave it unsaved.

FastUse finds controls by name, runs several steps in one call and returns the result to your agent. Where the app supports background input, you can keep using your mouse while the agent works.

## How it works

![An MCP client sends requests to FastUse over stdio. FastUse reads web pages through a browser extension and desktop apps through native accessibility APIs.](assets/readme/routing.svg)

<details>
<summary><strong>Explore the MCP tools</strong></summary>

| Goal | MCP tools | What the agent can do |
| --- | --- | --- |
| Read a page | `browser_state` | Find links, fields and headings in a controlled tab. |
| Use a site | `browser_act` | Navigate, fill forms, scroll, wait for content and extract text. |
| Inspect an app | `list_windows`, `get_window_state` | Identify a window and read its controls. |
| Use an app | `act` | Click controls, enter text and send shortcuts. |
| Connect steps | `coordinate` | Pass extracted values between ordered stages. |
| Repeat a task | `workflow` | Record, list and replay a saved sequence. |
| Delegate a task | `delegate` | Hand a task to a configured model runner. |

Use `filter` to narrow a large page or window and `diff: true` to see changes since the last observation. Both `act` and `browser_act` support `optional: true` on individual steps. Set `observe: false` on a batch only when you can skip the final state check.

The optional `screenshot` tool can help with canvas content. Set `FASTUSE_SCREENSHOT=1` in the server environment to expose it. On macOS, screen capture may require Screen Recording permission.

</details>

## Quickstart

### 1. Install FastUse

**Windows** · Download [install.ps1](https://github.com/anassagd432/fastuse/releases/latest/download/install.ps1) from the [latest release](https://github.com/anassagd432/fastuse/releases/latest). Review the script, then run it from its folder in PowerShell. It installs the released binary and runs setup. Open a new terminal afterward.

```powershell
.\install.ps1
fastuse doctor
```

**macOS or Windows from source** · Install [Rust and Cargo](https://rustup.rs/) and Git, then run the following in a terminal.

```sh
git clone https://github.com/anassagd432/fastuse.git
cd fastuse
cargo install --path . --locked
fastuse setup
fastuse doctor
```

If the shell cannot find `fastuse`, check that Cargo’s `bin` directory is on your PATH.

### 2. Connect your agent

`fastuse setup` registers the browser bridge and updates detected client configurations for Antigravity, Codex, Claude Code, Claude Desktop, Cursor and Windsurf. Review the setup output, then restart your client. Use `fastuse setup --no-agy` to skip Antigravity integration.

Try this **read-only request** in your agent first.

> Use FastUse to list my open windows. Return only the app names. Leave every window as it is.

If your agent can call `list_windows` and return the expected apps, the desktop connection works. On macOS, check **System Settings → Privacy & Security → Accessibility** if access is denied.

<details>
<summary><strong>Configure one MCP client manually</strong></summary>

For a manual installation, skip automatic setup after building from source. Run `fastuse browser-install` if you need the browser bridge. Set the server command to the absolute path of the installed binary if your client cannot find `fastuse` on its PATH.

For clients that use `mcpServers`, merge this entry into your existing JSON configuration.

```json
{
  "mcpServers": {
    "fastuse": { "command": "fastuse", "args": [] }
  }
}
```

For Codex, add this section to `~/.codex/config.toml` if it is missing.

```toml
[mcp_servers.fastuse]
command = "fastuse"
args = []
```

For Claude Code, run `claude mcp add fastuse -- fastuse`. Restart the client and check its tool list.

</details>

### 3. Connect a browser

For Brave, Chrome or Edge, launch a separate automation profile for your first test.

```sh
fastuse browser-open --isolated
fastuse doctor
```

Check the browser connection in the diagnostic output. An isolated profile has its own sign-ins. To work in a profile you already use, follow the steps below.

<details>
<summary><strong>Use an existing tab or fix a disconnected browser</strong></summary>

1. Run `fastuse extension-path` to find the unpacked extension.
2. Open `brave://extensions`, `chrome://extensions` or `edge://extensions` in the intended profile. Enable **Developer mode**, choose **Load unpacked** and select that folder. If FastUse is already installed there, reload it.
3. Run `fastuse doctor` again. On the page you want to share, open the FastUse extension and choose **Share this tab**.
4. Ask your agent to read the shared page with `browser_state`. To stop access, select **Stop sharing this tab**.

`fastuse browser-open` can reuse a connected browser. If the browser is running without a connection, FastUse may open an isolated window. Save your work before using `--relaunch`, which restarts the browser.

</details>

## Examples

### Read a heading in one call

Pass this JSON to `browser_act`. It opens an example page, waits for the heading, then reads it. The expected heading is **Example Domain**.

```json
{
  "session_id": "heading-check",
  "steps": [
    { "tool": "navigate", "url": "https://example.com/" },
    { "tool": "wait", "selector": "h1" },
    { "tool": "extract", "selector": "h1", "save_as": "heading" }
  ]
}
```

<details>
<summary><strong>Repeat the same steps on several pages</strong></summary>

Use `items` to substitute each URL into a sequence. This example saves a reusable macro named `read_headings`.

```json
{
  "macro_save": "read_headings",
  "items": [
    { "url": "https://example.com/" },
    { "url": "https://example.org/" }
  ],
  "steps": [
    { "tool": "navigate", "url": "{{url}}" },
    { "tool": "wait", "selector": "h1" },
    { "tool": "extract", "selector": "h1" }
  ]
}
```

To reuse it, call `browser_act` with a new list.

```json
{
  "macro_name": "read_headings",
  "items": [{ "url": "https://example.net/" }]
}
```

</details>

<details>
<summary><strong>Type a draft in a desktop app</strong></summary>

Open a blank Notepad document on Windows. Use `list_windows` and `get_window_state` to confirm the target. For a single matching window, pass this to `act`.

```json
{
  "window": "Notepad",
  "steps": [{ "tool": "type_text", "text": "Release checklist\n" }]
}
```

If several windows match, use the specific `window_id` from `list_windows`. Check the resulting text before saving or repeating the action.

</details>

<details>
<summary><strong>Run with a local model or use push-to-talk</strong></summary>

The default build includes the model runner. With Ollama running and the model installed, try the following commands.

```sh
fastuse models
fastuse run --provider ollama --model qwen2.5:7b "List the open windows"
```

For a local GGUF file, install `llama-server` and use `fastuse run --gguf ./model.gguf "List the open windows"`. Run a saved workflow with `fastuse run --workflow my_saved_flow`.

For push-to-talk, choose a speech provider explicitly. For example, `fastuse voice --stt-provider openai` sends audio to OpenAI and requires credentials. See `fastuse --help` for available options.

</details>

## Performance

![Historical Windows medians in milliseconds. List windows 0.9, click 1.8, set a value 2.2, type 20 characters 3.6, read the UI tree 29.0.](assets/readme/latency.svg)

These [historical measurements](https://github.com/anassagd432/fastuse/blob/a51a1ef63a5a181e2add71f95f975615c3d1b596/README.md#L35-L46) cover individual operations in a persistent MCP session on Windows 11 with an AMD Ryzen 9 and RTX 3070. A full task also includes model responses, page loads and any approvals.

<details>
<summary><strong>View the numbers and measure your setup</strong></summary>

| Desktop operation | Median |
| --- | ---: |
| List windows | 0.9 ms |
| Click an element | 1.8 ms |
| Set a 20-character value | 2.2 ms |
| Type 20 characters | 3.6 ms |
| Read a window’s UI tree | 29 ms |
| Set a value, click and observe in one batch | ~66 ms |

Run `fastuse report` to inspect local latency percentiles or `fastuse dashboard --open` to view the HTML report. The [benchmark scripts](bench/) include the Windows test harness.

</details>

## Permissions

- **Browser scope.** The extension works with tabs it opens and eligible tabs you share. It blocks [selected sensitive domains](extension/background.js), including some payment and sign-in pages. Use the extension popup to pause it. Desktop automation has separate permissions.
- **Foreground input.** Hotkeys and steps with `delivery_mode: "foreground"` can interrupt you. Check the target window first.
- **Data handling.** FastUse runs on your machine. Your MCP client and configured model or speech provider may receive page content, window titles, text or audio. Choose a provider appropriate for the data.
- **Uncertain results.** If an action times out, inspect the current state before retrying. A click on a download link alone cannot confirm that a file finished downloading.

---

[MIT License](LICENSE) · [Releases](https://github.com/anassagd432/fastuse/releases) · [Report an issue](https://github.com/anassagd432/fastuse/issues)
