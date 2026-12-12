# swarm-runner

swarm-runner runs a team of AI coding agents on one of your git repositories. A coordinator
agent splits the work, worker agents build, review and test it on a shared message board, and
the tool merges only work that an independent reviewer approved and that passes your checks.
It is for developers who already use command-line coding agents and want several of them to
work on one task with checks between them.

## What you need

- To build from source: Rust 1.85 or newer (the crate uses edition 2024), with `cargo`. The
  macOS app needs no Rust.
- `git` 2.38 or newer, and a POSIX shell (`sh`). The built-in checks are shell scripts.
- At least one agent command-line tool from the table below, installed and signed in. Every
  agent turn spends your own subscription usage or API credit with that tool. A run starts
  several agents and swarm-runner sets no spending limit.
- Optional: Node.js, Playwright and Chromium, for screenshot checks of web apps
  (`npm install -D playwright && npx playwright install chromium`).

| Provider | Program it runs | Signed in when |
| --- | --- | --- |
| Claude Code | `claude` | `ANTHROPIC_API_KEY` is set, or a credentials file exists in `~/.claude` |
| Codex | `codex exec` (`codex-acp` is also detected) | `OPENAI_API_KEY` is set, or `~/.codex/auth.json` exists |
| Pi | `pi --mode rpc` | a provider API key is set, or `~/.pi/agent/auth.json` exists |
| Oh My Pi | `omp acp` | `omp` lists models or accounts |
| OpenCode | `opencode acp` | a provider API key is set, or OpenCode's own config exists |
| Antigravity | `agy acp` (see below) | `swarm-runner auth antigravity` has signed in |
| Any other ACP agent | the `command` you set in `models.toml` | not checked |

When swarm-runner looks for installed tools, and when it runs as a macOS login service, it
searches your `PATH`, then `~/.bun/bin`, `~/.cargo/bin`, `~/.local/bin`, `/opt/homebrew/bin`,
`/opt/homebrew/sbin`, `/usr/local/bin`, `/usr/bin` and `/bin`. An app opened from Finder is
given a bare `PATH`, so the macOS app first asks your login shell for the `PATH` your terminal
has (it runs `$SHELL -ilc`, so your shell's startup files run once). When you start it from a
terminal, `claude`, `codex` and `pi` are run from your `PATH` unless you set `command` in
`models.toml`. Antigravity is the exception: `agy` must be on your `PATH`, or a copy installed
by the T3 Code app under `~/.t3/tools/antigravity-acp/` is used. swarm-runner keeps its own
Antigravity sign-in under the hub home: `swarm-runner auth antigravity` signs in, and with
`--import-from-t3` it copies an existing sign-in from the T3 Code app's folder instead (only
when you run that command; it never changes that folder). API keys can also be saved in the
Hub's settings; they are stored in the hub home folder.

## Install and first run

**The macOS app.** Download `Swarm-Runner-<version>-arm64.dmg` (Apple Silicon) or
`Swarm-Runner-<version>-x86_64.dmg` (Intel) from the
[latest release](https://github.com/bristowbuilt/swarm-runner/releases/latest), open it, and
drag Swarm Runner into Applications. It needs macOS 11 or newer. It is signed with a Developer
ID and notarized by Apple.

The app shows the Hub in its own window. **Setup & Settings** lists the agent tools it found,
and opens by itself while none is ready. Once one is, add a repository with **+ Add**. Settings
also shows when a newer release is out. The program inside the app is the command-line tool
too: where this guide says `swarm-runner`, run
`"/Applications/Swarm Runner.app/Contents/MacOS/swarm-runner-desktop"`.

**With Homebrew.** This installs the same app and puts `swarm-runner` on your `PATH`:

```sh
brew tap bristowbuilt/swarm-runner https://github.com/bristowbuilt/swarm-runner
brew trust bristowbuilt/swarm-runner
brew install --cask swarm-runner
```

**From source.**

```sh
git clone https://github.com/bristowbuilt/swarm-runner.git
cd swarm-runner
cargo build --release
./target/release/swarm-runner doctor --target /path/to/your/repo
./target/release/swarm-runner ui --repo /path/to/your/repo
```

`doctor` checks the programs the built-in checks need, plus Claude Code and Antigravity. Add
`--json` to also see the model setting it will use. `ui` starts the Hub and prints its address.
Open `http://127.0.0.1:7742` in a browser. The binary is self-contained: the Hub page and the
built-in prompts and checks are compiled into it.

To start one run from the terminal without the Hub:

```sh
./target/release/swarm-runner run "Fix the off-by-one in the pager" --target /path/to/your/repo --proof-tier none
```

Without `--proof-tier none` a terminal run uses the default tier, which has the team write and
lock a spec before building.

Commands (each has `--help`):

| Command | What it does |
| --- | --- |
| `ui` | Start the Hub (default port 7742) |
| `stop` | Ask a running local Hub to shut down cleanly (default port 7742) |
| `run` | Start one run from the terminal |
| `resume` | Resume an interrupted run from its run folder |
| `status` | Show a run's board, members and checks |
| `doctor` | Check the programs it needs; with `--json`, also the model setting in use |
| `check` | Run the project checks the agents run |
| `gc` | Report leftover `swarm/*` branches, worktrees and run folders (changes nothing) |
| `auth` | Sign in to Antigravity for swarm-runner's own profile |
| `pair` | Make a one-time link for phone or LAN access |
| `service` | Install or manage the Hub as a macOS login service |
| `visual-qa`, `impact`, `render-prompt`, `board`, `mcp-serve` | Tools the agents use; also usable by hand |

## The Hub

`swarm-runner ui` serves a web page on `127.0.0.1`, port 7742 unless you pass `--port`.
`--hub-home <dir>` picks the folder it keeps its data in (default `~/.swarm-runner`).

In the Hub you:

- add repositories;
- talk to the Advisor, one agent per repository that reads your code and proposes briefs;
- launch a brief as a run, or several as a batch (2 to 16 tickets in one run), and say which
  brief in a batch starts after which;
- watch each run's board, diff and activity, send it a message, or stop it;
- answer decision cards when the Advisor needs you, and look at screenshots in design runs;
- choose which model each role uses, test a model, and see what is installed.

For a small change (at most eight files) the Advisor can send a Mechanic instead of a full
run. It works in its own worktree, runs the checks, merges, and can be undone from the Hub.

Stopping the Hub cleanly (`swarm-runner stop`, `Ctrl-C`, `SIGTERM`, or tray **Quit** in the
desktop app) shuts down active swarms and marks those runs as interrupted; their worktrees are
kept and the runs can be resumed. On Windows, the Hub runs inside a kill-on-close Job Object so
descendant agent processes exit automatically if the Hub is forcibly terminated, and
`swarm-runner stop` requests a clean shutdown over loopback HTTP. On macOS, `launchd` only
restarts the installed `service` after a crash, so a clean `swarm-runner stop` will stay stopped
until you run `swarm-runner service restart`.

## How a run works

A run starts with a coordinator agent working in your repository's main checkout. It adds
workers. Each worker is an agent with a role. Agents coordinate through the run's board.

Every run has one of three modes. The tool refuses roles the mode does not allow.

| Mode | Roles allowed | Extra checks before the run can finish |
| --- | --- | --- |
| `standard` | scout, spec-author, spec-challenger, builder, tester, reviewer, seam-reviewer, challenger, visual-critic, qa, helper | locked specs and recorded verification, when the proof tier needs them |
| `quick_fix` | builder, reviewer, qa | none beyond the common ones |
| `design_iteration` | builder, visual-critic, reviewer, qa | a passing screenshot check, always |

Runs from the terminal use `standard`. In the Hub the brief sets the mode.

- **Scouts** (`standard` only) answer one question each about code nobody has mapped. They are
  read-only, work in the main checkout, and get no worktree or branch. By default they use
  the reviewers' model, not the builders'.
- **Builders** each get their own git worktree and branch, and a list of paths they own.
- **Tickets.** A batch has one ticket per brief; any other run has one ticket. Each builder
  and each reviewer can be put on a ticket. A reviewer on a ticket may sign off only that
  ticket's builders. A reviewer on no ticket may sign off anyone, or the whole run.
- **A sign-off is of one commit.** An approval is refused if the builder's worktree has
  uncommitted changes. The tool then runs the full check on that commit; if it fails, the
  approval is refused. A new commit needs a new sign-off.
- **The merge queue** merges an approved commit into the branch your main checkout had when
  the run started, one merge at a time, after any tickets it depends on. It stops if you
  switched branches or are in the middle of a merge. On a conflict it tells the builder to
  rebase and be signed off again. It does not push.
- **The finish gate.** The coordinator's final `[done]` post is refused until: the full check
  passed on the final `HEAD`; every live builder's current commit is approved and merged, or a
  reviewer approved the whole run at `HEAD` (a batch always needs that approval of the whole
  run, from a reviewer on no ticket); no commit since the start lacks an approval; and
  the mode's extra checks above pass. In a project whose setting lists
  `domains = ["frontend-ui"]`, a screenshot check is also needed when the front end changed.
  The coordinator can override a gate with a written reason, which you see.

The proof tier (`none`, `contract`, `stateful` (default), `formal`) decides how much spec work
`standard` runs need. Set it in the project file below or with `run --proof-tier`.

## Configuration

swarm-runner reads these files. None is required.

**Model setting.** The first one found wins as a whole file; files are not merged:
`<repo>/.swarm/models.toml`, then `<repo>/models.toml`, then `<hub home>/models.toml` (the Hub Settings window
**Save** button writes this one). With none, it picks models from the tools it finds
installed and signed in. If it finds none, the first agent fails to start and posts an error on
the board.

```toml
[defaults]
driver = "claude"      # claude, codex, pi or acp
provider = "claude"
model = "sonnet"

[roles.reviewer]       # one table per role that differs from the defaults
driver = "codex"
provider = "codex"
model = "gpt-5.4"

[failover]
chain = ["sonnet", "opus"]   # models to switch to when one runs out of quota
```

For an ACP agent add `command`, for example `command = ["omp", "acp"]`.
`models.example.toml` in this repository is a fuller example.

**Project setting.** `<repo>/.swarm.toml`, else `<repo>/.swarm/project.toml`:

```toml
[project]
name = "my-app"
proof_tier = "contract"
jigs = ["typescript"]   # rust, typescript, python; detected from your files when left out
```

**Hub home** (`~/.swarm-runner`, or `--hub-home`, or the `SWARM_HUB_HOME` variable) holds
`repos.json`, `models.toml`, `secrets.json` (saved API keys), `user.md` (global memory, which
you can edit in the Hub), `remote.json` (remote access, mode 0600), attachments, `hub.log` and the
`antigravity/` sign-in profile.

Each repository can override the built-in role prompts and checks with files under
`<repo>/.swarm/roles/`, `<repo>/.swarm/profiles/` and `<repo>/.swarm/jigs/`. A file there
replaces the built-in one whole, so start from a copy of the one in `packs/`: the coordinator's
role file, for example, holds the working rules for every mode.

## What it does to your repository

- It writes under `<repo>/.swarm/`: `advisor.db` and `advisor.md` (the Advisor's records and
  notes), one folder per run under `.swarm/runs/<run-id>/`, and a temporary worktree per
  Mechanic change under `.swarm/mechanics/`. Add `.swarm/runs/`, `.swarm/mechanics/` and
  `.swarm/advisor.db*` to your `.gitignore`; it does not do this for you.
- A run folder holds the board database (`run.db`), the plan, notes, and the builders'
  worktrees under `worktrees/<worker>/`.
- Each builder gets a branch named `swarm/<worker>-<8 hex characters>`.
- Approved work is merged into the branch your main checkout was on. A merge is refused,
  and nothing is changed, if it would replace a file of yours that git does not track (ignored
  files included) or change a file you have edited and not committed. The coordinator works in your
  main checkout.
- When a run completes or is stopped: a worker's uncommitted changes are saved as one commit on
  its branch, then its worktree is removed (never with `--force`). A `swarm/` branch is deleted
  only if all its commits are on your current branch. Other branches are kept. A Mechanic's
  temporary worktree is removed with `--force` when it finishes.
- Interrupted runs keep their worktrees so they can be resumed. Run folders are kept.
  `swarm-runner gc` reports what is left and why; removing it is up to you.
- If you turn on the GitHub integration for a repository, a run can push a branch and open a
  pull request. It is off unless you turn it on.

## Safety

- Agents run as you, with your shell, your files and your credentials. Claude Code is started
  with `--permission-mode bypassPermissions`, Codex with `--sandbox workspace-write` and
  `approval_policy="never"`, Pi with all its tools, and ACP agents have their permission
  requests approved. Run it only on code and machines where that is acceptable.
- Scouts get tools that read and search, and no shell (under Codex, its read-only sandbox).
- The Advisor and the model tests in the Hub's settings are told to read only, and that is
  enforced less strictly than for scouts. Under Claude Code the file-editing tools are switched
  off but the shell stays fully open, so a shell command can still change files. Under ACP
  agents a shell command is refused only when it contains a word from a list of known
  file-changing commands, which is a best effort. Codex runs in its read-only sandbox. Pi gets
  its read tools, plus any tools your own Pi extensions add.
- Each agent gets its own token for the run's board, and the tool checks roles and owned paths
  against that token. This keeps honest agents apart. It does not stop an agent that sets out
  to hide files from the tool's own checks, for example with an ignored symlink or
  `git update-index --assume-unchanged`. The independent reviewer reading the diff is the
  defence against that.
- The Hub listens on `127.0.0.1` only. With `ui --remote` (or a non-loopback `--bind`) it
  listens on other addresses too. Then every request from another machine needs a session
  cookie or bearer token signed with a secret in `remote.json`. You get one by opening a
  one-time pairing link from `swarm-runner pair` or the Hub's Remote Access settings (valid 10
  minutes by default). Only `/`, `/health` and the pairing routes are open without it. Requests
  from the machine itself are not checked. So do not put a proxy on the same machine in front
  of the Hub (`tailscale serve`, Caddy, ngrok): every request would then arrive from the
  machine itself and skip the check. Traffic is plain HTTP; use it on a network you trust,
  such as a VPN.

## Status and known limits

- Version 0.2.0. It is young.
- It is developed on macOS and tested in CI on macOS and Windows. `service` uses macOS
  `launchd` and works only there. Releases carry signed and notarized macOS builds, unsigned
  Windows installers (`.msi` and `.exe`), and experimental Linux builds (`.AppImage` and `.deb`).
- The merge queue does not run checks on the merged result. The finish gate's full check on the
  final `HEAD` is what catches two changes that pass alone and fail together.
- Merges from all runs in one Hub wait on one lock.
- There are no published measurements of speed or quality.

## Developing

Run these three before sending a change:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace --no-fail-fast
```

Unit tests sit next to the code in `src/`. Integration tests are files in `tests/it/`, declared
in `tests/it/main.rs` and built as one binary; a file that is not declared there is not
compiled. `tests/pdd_universal_harnesses.rs` and `tests/integration_supervisor.rs` are separate
binaries; `tests/it/main.rs` says why.

The tests use temporary folders and stand-in agents. They do not need any agent tool installed
or signed in, and they do not read or write your hub home. Tests that look for installed tools
rerun themselves with an empty home folder and stand-in programs (`tests/it/isolated.rs`).
Some tests run the Hub's JavaScript and a Playwright stand-in, so they need Node.js on `PATH`.

## Releasing

1. Set the new version in `Cargo.toml`, `desktop/Cargo.toml` and `desktop/tauri.conf.json`,
   and refresh both lock files (`cargo check` at the root and in `desktop/`).
2. Optionally rehearse: `gh workflow run release.yml --ref main` builds everything and
   publishes nothing.
3. Push a tag `v<version>`. `.github/workflows/release.yml` builds, signs and notarizes the
   macOS app, and publishes the release. Every installed app then offers the update.
4. Update the Homebrew cask by hand: in `Casks/swarm-runner.rb`, set `version` and the two
   `sha256` values to the `.dmg` lines of the release's `SHA256SUMS.txt`. Check it before
   pushing, from a temporary tap of your checkout:

   ```sh
   brew tap local/swarm-runner "$PWD"
   brew trust local/swarm-runner
   brew audit --cask --online --strict local/swarm-runner/swarm-runner
   brew untap local/swarm-runner
   ```

   Until this is pushed, `brew install` keeps installing the previous release.

Signing uses six repository secrets: `APPLE_SIGNING_IDENTITY`, `APPLE_CERTIFICATE_P12`,
`APPLE_CERTIFICATE_PASSWORD`, `APPLE_ID`, `APPLE_TEAM_ID` and `APPLE_APP_PASSWORD`. If any is
missing, the release still builds, with an unsigned macOS app, and its notes say so. The
Developer ID certificate expires on 2028-01-05.

## Licence

MIT. See [`LICENSE`](LICENSE).
