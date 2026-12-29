# The Blood CLI on Windows

Built from the same package as the Mac program. `.github/workflows/blood-windows.yml` builds and tests it on
GitHub's `windows-latest` (x64) and `windows-11-arm` (ARM64) at each push to this branch, and keeps the programs and all logs. It has not
run on a person's PC with real agents: the steps below are for that.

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
| `bloodlinew.exe`, which starts the service with no window | `bloodlinew/` |
| Windows branches in the shared files (setup, hooks, callers, tool locations, attachments, network) | the other `.blood` files |
| iroh for Windows (the same small Rust library as on the Mac) | `iroh-shim/` |
| SQLite, compiled in (Windows has none a program may link) | `vendor/sqlite/sqlite3.c`, from `libsqlite3-sys` 0.40.0 |

## Results on Windows

2026-12-28, run 52410492325, one machine for both programs, the test build of each. `windows-suites.py` runs
every suite in `../tests` and compares them test by test.

| | Rust | Blood |
|---|---|---|
| The repo's Rust suites | 546 of 546 | **546 of 546** |
| `blood test` | | **59 of 59** |

| Suite | Rust | Blood | Suite | Rust | Blood |
|---|---|---|---|---|---|
| capture | 20/20 | 20/20 | mcp_tools | 33/33 | 33/33 |
| cli | 73/73 | 73/73 | memory_store | 24/24 | 24/24 |
| code | 4/4 | 4/4 | memory_sync | 13/13 | 13/13 |
| daemon_ipc | 7/7 | 7/7 | memory_tools | 13/13 | 13/13 |
| daemon_windows | 11/11 | 11/11 | net_two | 19/19 | 19/19 |
| dialog | 4/4 | 4/4 | pipe_node | 3/3 | 3/3 |
| directory | 12/12 | 12/12 | platform | 2/2 | 2/2 |
| embed_model | 2/2 | 2/2 | push_claude | 1/1 | 1/1 |
| embed_model_load | 1/1 | 1/1 | push_codex | 4/4 | 4/4 |
| envelope | 21/21 | 21/21 | relay | 8/8 | 8/8 |
| envelope_sig | 7/7 | 7/7 | service | 5/5 | 5/5 |
| files_net | 10/10 | 10/10 | sessions_ipc | 22/22 | 22/22 |
| holds | 18/18 | 18/18 | socket_owner | 6/6 | 6/6 |
| hooks | 44/44 | 44/44 | spark | 24/24 | 24/24 |
| identity_ipc | 1/1 | 1/1 | team_cli | 14/14 | 14/14 |
| join | 39/39 | 39/39 | update | 9/9 | 9/9 |
| mail_ipc | 10/10 | 10/10 | workers | 62/62 | 62/62 |

- No test was changed, weakened or left out. `perf` and `bench_ops` have no tests on Windows; tests marked
  `ignored` (helpers, and those that download the memory model) were not run, for either program.
- That was before the program was called `bloodline`. Since then: 550 of 550 for both programs, on x64 and on ARM64
  (run 52569779776, 2026-12-29), 4 of them new in `upgrade`. The latest numbers are in `RESULTS.md`.
- Not all of it is evidence about Blood. dialog, platform, memory_store, identity_ipc, embed_model and
  embed_model_load (34 tests) try the Rust library only, and so do some tests in other suites (on the Mac 53
  of 530 pass with no program at all; not counted on Windows).
- The first full run, before the fixes below: 466 of 546, and 53 of 58 of `blood test`.
- Two tests failed once under load and passed by themselves, in the run before: one for each program (Blood: a
  hook took 1.7 s in the first suite of a fresh machine, where 0.45 s is allowed; Rust: one in daemon_ipc).

### What was wrong, and is fixed

- **The service broke its own memory as it stopped**: the pipe it listened on was let go twice.
- **No `.cmd` program started** unless it was npm's, so no such worker, listing or push. Others go through
  `cmd.exe` now, quoted as Rust's std does it.
- **Short folder names** (`RUNNER~1`) stayed as they were, so a folder that was turned off was still shown.
- **Folders were compared with `/`**: capture kept what runs in hidden folders, mail was not pushed to Codex's
  own service, `workers clean` found nothing.
- Claude Code sessions were listed as reached at once, which Windows cannot do.
- Ctrl-Break ended the service without its goodbye. One whose program was gone wrote its process id anyway.
  What an update put aside was not cleared at the start.
- A stopped OpenCode worker never ended. And a stopped worker's process id could be ended after another program
  had it.
- The five failing tests in `blood test` assumed Unix (`/`, file modes, `cd ... &&`). Each now checks the same
  thing in Windows' terms, and the same as before on the Mac.

### Not tried on Windows

- Real Claude Code, Codex, Cursor, Grok or OpenCode, WSL, the question window with a person at it, a second
  computer, the memory model, a real signed update.
- The release build (`build-windows.ps1 -Release`) beyond `--version`, which the script checks, and an ARM PC of a person.

## Try it on a PC

64-bit Windows 10 or 11 on Intel or AMD, or Windows 11 on ARM (install Blood with `-Arch x64` there, in step 1: it has no
ARM64 compiler, and its x64 one runs there and builds ARM64). Use PowerShell for every step.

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

It ends with `bloodline 0.12.0` and the two programs in `C:\lb\blood\out`. Lines in red are often only progress. If it
stops before that, stop here and send `1-build.txt`. If you open a new window later, run the
`$out = ...` line again.

### 4. The built-in tests

```powershell
blood test 2>&1 | Tee-Object "$out\2-tests.txt"
```

It ends with a line like `passed=59 failed=0`.

A command that never comes back is a finding too: press Ctrl+C and note which one.

### 5. A trial apart from your real Lightbulb

Nothing here touches your real setup: it uses its own folder, and makes no scheduled task.

```powershell
$env:LIGHTBULB_CONNECT_HOME = "$env:TEMP\lb-trial"
$env:LIGHTBULB_CONNECT_NO_LAUNCHCTL = '1'
$lb = 'C:\lb\blood\out\bloodline.exe'
& {
  & $lb who
  & $lb team
  & $lb doctor
  Get-Content "$env:LIGHTBULB_CONNECT_HOME\daemon.log" -Tail 40
  Get-Acl "$env:LIGHTBULB_CONNECT_HOME" | Format-List Owner, AccessToString
} 2>&1 | Tee-Object "$out\3-trial.txt"
Get-Process bloodline* | Where-Object Path -like 'C:\lb\*' | Stop-Process
Remove-Item Env:LIGHTBULB_CONNECT_HOME, Env:LIGHTBULB_CONNECT_NO_LAUNCHCTL
```

`who` starts the service by itself and must answer within a few seconds. The folder must be yours alone
(you, and nothing for "Users" or "Everyone"). `doctor` may complain that the agents are not connected
to the trial; that is expected.

### 6. The Rust tests against this program (optional, slow)

```powershell
cd C:\lb
cargo test --no-run
Copy-Item blood\out\bloodlinew.exe target\debug\lightbulbw.exe -Force
$env:LIGHTBULB_TEST_BIN = 'C:\lb\blood\out\bloodline.exe'
cargo test --no-fail-fast -- --test-threads 4 2>&1 | Tee-Object "$out\4-rust-tests.txt"
Remove-Item Env:LIGHTBULB_TEST_BIN
```

### 7. For real, with your agents

This replaces the Lightbulb installed on the PC, if there is one. Keep a copy first:

```powershell
Copy-Item "$env:USERPROFILE\.lightbulb" "$env:USERPROFILE\.lightbulb-before" -Recurse -ErrorAction SilentlyContinue
cd C:\lb\blood
powershell -ExecutionPolicy Bypass -File build-windows.ps1 -Release
.\out-release\bloodline.exe setup
```

Open a new PowerShell and check, in this order:

1. `bloodline doctor` shows no failures.
2. Start Claude Code and Codex in two folders. `bloodline who` lists both.
3. In one, ask: "send the other session a message saying hi". It arrives in the other.
4. `bloodline invite` on the Mac, run the line it prints on the PC, then `bloodline who --all` on both.
   Send a message each way, one with a file attached.
5. Sign out of Windows and in again: `bloodline who` answers, and no black window stays open.
6. Then, for the record:

```powershell
$out = "$env:USERPROFILE\Desktop\lightbulb-test"
& { bloodline doctor; schtasks /Query /FO LIST | Select-String Bloodline } 2>&1 | Tee-Object "$out\5-real.txt"
Copy-Item "$env:USERPROFILE\.lightbulb\connect\daemon.log" $out
```

To go back to the released version: `irm https://github.com/TheLightbulbCompany/cli/releases/latest/download/install.ps1 | iex`

### 8. What to send back

- The folder `lightbulb-test` from the Desktop.
- For anything that went wrong: the step number, what you saw, and a screenshot if a window was involved.

Never send `identity.key` or the `.lightbulb` folder itself.
