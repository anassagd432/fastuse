# FastUse Permissions & Security Model

FastUse balances low-friction everyday UI assistance with strict, non-bypassable operating system and policy boundaries.

---

## 1. Permission Modes (Persistent Onboarding & Tray Management)

During first-run onboarding (`fastuse onboarding` or first launch of the Windows Companion), the operator chooses one of two explicit UI permission modes, stored atomically in `%LOCALAPPDATA%\fastuse\permissions.json` (Windows) or `~/.fastuse/permissions.json` (macOS/Linux):

| Mode | Scope Covered | Persistence |
|---|---|---|
| **`Ask Each Session`** *(Conservative Default)* | Prompts once per interactive session before allowing routine desktop/browser UI interactions; revocation or session exit clears the session grant. | Mode preference persists across restarts & updates; grant resets each session. |
| **`Always Allow UI`** *(Low-Friction Companion Mode)* | Automatically authorizes **eligible routine UI interactions**: clicking, scrolling, typing into non-secret fields, routine navigation/window switching, and supported semantic UIA/DOM actions. | Persists across restarts and binary updates until modified or revoked via Tray Menu or `fastuse permissions`. |

Unattended MCP invocations with neither `--approve-tools` nor an active `Always Allow UI` / approved session grant remain **fail-closed** (`DenyAllBroker`).

---

## 2. Non-Negotiable Sensitive-Action Gates

`Always Allow UI` **never** grants blanket approval. The following action classes maintain independent mandatory protections regardless of UI permission mode:

1. **Shell Commands (`RiskClass::ShellWrite`, `RiskClass::Network`)**: Classified via `PolicyEngine::classify_shell` (detecting command chaining, subshells, redirections, inline interpreters, network binaries, and non-allowlisted tools) and executed inside a Windows Job Object + Restricted Token or macOS Seatbelt sandbox.
2. **File Writes Outside Workspace & Overwrites (`RiskClass::FileWrite`, `RiskClass::Overwrite`)**: Symlink-safe canonical path checks enforce workspace jails. Any file overwrite, deletion, or destructive operation (`rm`, `mv`, `git reset --hard`, `delete_workflow`, `overwrite: true`) **always requires an interactive per-action human approval** (clickable `ConfirmCard` or CLI `fastuse task respond`) — even when `--approve-tools` or `Always Allow UI` is enabled.
3. **Credential & Secret Access (`RiskClass::CredentialAccess`)**: Hard-denied across all surfaces. Password fields, `cc-*` payment fields, OTP inputs, `.env`, SSH/AWS/GPG keys, browser `Login Data` / `Local State`, and OS credential stores are blocked at both policy and DOM/UIA layers.
4. **Payments, External Communications & Publishing**: sensitive domains (banking, payment processors, auth providers, password managers, crypto wallets) are blocked in the browser extension; actions flagged as external message/email submission, publishing, or checkout require explicit per-action confirmation.
5. **Untrusted Webpage / UI Content (`tainted_hint == true`)**: All external DOM, UIA, and terminal stdout strings pass through `UntrustedContent::from_raw` (`scan_prompt_injection`). When prompt-injection patterns are detected, `tainted_hint` escalates every subsequent mutating step to mandatory interactive human approval with a high-visibility amber `TAINTED` warning banner on `ConfirmCard`.

---

## 3. Denied / Expired Instruction Non-Bypass Invariant

> **Rule**: A denied or expired approval must never generate repeated requests or alternative tool workarounds for the same instruction.

FastUse enforces this deterministically via `InstructionDenialGuard`:
- Every user instruction / task turn carries an `instruction_id` (e.g., `task_id` or `turn_epoch`).
- When an approval request returns `Denied` or `TimedOut` (`Expired`), `InstructionDenialGuard::record_denial(instruction_id, tool, reason)` latches that `instruction_id` in memory and in SQLite (`approvals` table).
- Any subsequent mutating tool call under the same `instruction_id` — **even if the model switches from `browser_act` to `act`, `terminal`, `coordinate`, or `delegate`** — is immediately rejected before prompting the operator (`"denied: prior approval for this instruction was denied or expired; new user instruction required"`).
- Only a fresh explicit user instruction mints a new `instruction_id` and clears the latch.

---

## 4. OS Security Boundaries & Credential Storage

- FastUse never attempts to bypass Windows UAC, UIPI (User Interface Privilege Isolation), browser host permissions, or macOS TCC.
- Installer and companion run entirely under standard user privileges (`%LOCALAPPDATA%\Programs\fastuse`, `HKCU` native messaging keys).
- Provider API keys stored via `fastuse permissions set-key <provider>` use **Windows Credential Manager** (`CredWriteW` with `CRED_PERSIST_LOCAL_MACHINE` / per-user logon session) on Windows, never plaintext config files or conversational memory.
