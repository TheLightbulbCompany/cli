# The Blood CLI on Windows

Built from the same package as the Mac program. It has never run on Windows: this Mac cannot run or
link Windows programs. Everything below "What was checked" was checked here; the rest is step by step
for a PC.

## What is built

| Part | Where |
|---|---|
| Win32 calls, private files (only this account, by ACL), sealed identity key (DPAPI), home folder, environment | `win.blood` |
| File names, command lines, hook lines, WSL and shells, the scheduled task's XML | `win_names.blood` |
| Processes, jobs, who runs what | `win_proc.blood` |
| Named pipe between commands and the service, with the owner and proof checks of the Rust one | `win_pipe.blood` |
| Scheduled task, install and replace while running, `PATH`, firewall check | `win_service.blood` |
| The question window for held prompts | `win_dialog.blood` |
| Editing agents' settings without changing their line ends | `win_keep.blood` |
| `lightbulbw.exe`, which starts the service with no window | `lightbulbw/` |
| Windows branches in the shared files (setup, hooks, callers, tool locations, attachments, network) | the other `.blood` files |
| iroh for Windows (the same small Rust library as on the Mac) | `iroh-shim/` |
| SQLite, compiled in (Windows has none a program may link) | `vendor/sqlite/sqlite3.c`, from `libsqlite3-sys` 0.40.0 |

## What was checked, on the Mac

- The whole package passes `blood check`. Its tests pass on the Mac, with tables for Windows names, hook
  lines, shells, WSL, settings edits and command lines.
- Both programs were compiled for Windows x64: `blood build --target windows-x64`, then Clang with the
  flags a release uses. No errors.
- The iroh library compiled for Windows x64, with stand-in C headers for its cryptography.
- A trial link of `lightbulb.exe` with that library: every Windows function was found. Only the C
  runtime and SQLite were missing, which come from the PC's build tools and `sqlite3.c`.

**Not checked:** a real link, SQLite's own compile for Windows, and anything at run time: the pipe, the
ACLs, the sealed key, the scheduled task, the window, the firewall check, agents on Windows. The tests
that touch Windows itself run only there (`blood test`, step 4). ARM64 was not built.

## Try it on a PC

64-bit Windows 10 or 11 on Intel or AMD. Use PowerShell for every step.

### 1. Install the tools (once, several GB)

```powershell
winget install --id Microsoft.VisualStudio.2022.BuildTools --override "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
winget install --id LLVM.LLVM
winget install --id Rustlang.Rustup
irm https://raw.githubusercontent.com/anomalyco/blood/v0.0.25/tools/install/install.ps1 -OutFile "$env:TEMP\blood-install.ps1"
powershell -ExecutionPolicy Bypass -File "$env:TEMP\blood-install.ps1" -Version 0.0.25
```

Close PowerShell and open a new one. `blood --version` must say 0.0.25, and `cargo --version` must answer.
On a PC from before about 2013 (no AVX2), also run `$env:BLOOD_CPU = 'x86-64'` before building.

### 2. Bring the code over

On the Mac:

```sh
cd ~/lab/blood-cli/worktree && zip -qr ~/Desktop/lightbulb-blood.zip . -x '.git' '*/target/*' 'blood/vendor/lib/*' 'blood/vendor/test-keychain/*'
```

Copy `lightbulb-blood.zip` to the PC and unpack it to a short path, `C:\lb`, so that
`C:\lb\blood\package.blood` exists.

### 3. Build

```powershell
$out = "$env:USERPROFILE\Desktop\lightbulb-test"
mkdir $out
cd C:\lb\blood
powershell -ExecutionPolicy Bypass -File build-windows.ps1 2>&1 | Tee-Object "$out\1-build.txt"
```

It ends with `lightbulb 0.11.3` and the two programs in `C:\lb\blood\out`. Lines in red are often only progress. If it
stops before that, stop here and send `1-build.txt`. If you open a new window later, run the
`$out = ...` line again.

### 4. The built-in tests

```powershell
blood test 2>&1 | Tee-Object "$out\2-tests.txt"
```

It ends with a line like `passed=58 failed=0`.

A command that never comes back is a finding too: press Ctrl+C and note which one.

### 5. A trial apart from your real Lightbulb

Nothing here touches your real setup: it uses its own folder, and makes no scheduled task.

```powershell
$env:LIGHTBULB_CONNECT_HOME = "$env:TEMP\lb-trial"
$env:LIGHTBULB_CONNECT_NO_LAUNCHCTL = '1'
$lb = 'C:\lb\blood\out\lightbulb.exe'
& {
  & $lb who
  & $lb team
  & $lb doctor
  Get-Content "$env:LIGHTBULB_CONNECT_HOME\daemon.log" -Tail 40
  Get-Acl "$env:LIGHTBULB_CONNECT_HOME" | Format-List Owner, AccessToString
} 2>&1 | Tee-Object "$out\3-trial.txt"
Get-Process lightbulb* | Where-Object Path -like 'C:\lb\*' | Stop-Process
Remove-Item Env:LIGHTBULB_CONNECT_HOME, Env:LIGHTBULB_CONNECT_NO_LAUNCHCTL
```

`who` starts the service by itself and must answer within a few seconds. The folder must be yours alone
(you, and nothing for "Users" or "Everyone"). `doctor` may complain that the agents are not connected
to the trial; that is expected.

### 6. The Rust tests against this program (optional, slow)

```powershell
cd C:\lb
cargo test --no-run
Copy-Item blood\out\lightbulbw.exe target\debug\lightbulbw.exe -Force
$env:LIGHTBULB_TEST_BIN = 'C:\lb\blood\out\lightbulb.exe'
cargo test --no-fail-fast -- --test-threads 4 2>&1 | Tee-Object "$out\4-rust-tests.txt"
Remove-Item Env:LIGHTBULB_TEST_BIN
```

### 7. For real, with your agents

This replaces the Lightbulb installed on the PC, if there is one. Keep a copy first:

```powershell
Copy-Item "$env:USERPROFILE\.lightbulb" "$env:USERPROFILE\.lightbulb-before" -Recurse -ErrorAction SilentlyContinue
cd C:\lb\blood
powershell -ExecutionPolicy Bypass -File build-windows.ps1 -Release
.\out\lightbulb.exe setup
```

Open a new PowerShell and check, in this order:

1. `lightbulb doctor` shows no failures.
2. Start Claude Code and Codex in two folders. `lightbulb who` lists both.
3. In one, ask: "send the other session a message saying hi". It arrives in the other.
4. `lightbulb invite` on the Mac, run the line it prints on the PC, then `lightbulb who --all` on both.
   Send a message each way, one with a file attached.
5. Sign out of Windows and in again: `lightbulb who` answers, and no black window stays open.
6. Then, for the record:

```powershell
$out = "$env:USERPROFILE\Desktop\lightbulb-test"
& { lightbulb doctor; schtasks /Query /FO LIST | Select-String Lightbulb } 2>&1 | Tee-Object "$out\5-real.txt"
Copy-Item "$env:USERPROFILE\.lightbulb\connect\daemon.log" $out
```

To go back to the released version: `irm https://github.com/TheLightbulbCompany/cli/releases/latest/download/install.ps1 | iex`

### 8. What to send back

- The folder `lightbulb-test` from the Desktop.
- For anything that went wrong: the step number, what you saw, and a screenshot if a window was involved.

Never send `identity.key` or the `.lightbulb` folder itself.
