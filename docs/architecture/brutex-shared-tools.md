# brutex's shared tools in tickvault

Checked 2026-12-24. Owner decision and limits:
`.claude/rules/project/brutex-strategy-host-2026-10-29.md` §3.1.

| Tool | Where brutex keeps it | Used here? |
|---|---|---|
| Greeks and implied volatility | crate `greeks` | Yes, pinned |
| Moneyness (steps in, at or out of the money) | crate `greeks`, module `moneyness` | Yes, pinned |
| Lot sizes | crate `costs`, module `lot` | No: needs change 1 |
| F&O ban list | program `spikefade`, file `ban.rs` | No: needs change 2 |

The pin is commit `4bbd37df547b38f47a14d8e1b970df85540a395f`, the head of
brutex's `main` on 2026-12-24.

## What tickvault does with it

`crates/app/src/brutex_tools.rs` is the only file that may name brutex's code.
It turns paise into rupees and natural units into the units a screen prints.
With `[brutex_tools] enabled = true` it checks known answers once at boot and
logs the result. It ships off.

Since 2026-12-24 the option chain asks it for the volatility and Greeks of
every option once a minute (`crates/app/src/option_chain/greeks.rs`), to show
and to save, and the morning check runs the known answers each session morning
(`crates/app/src/premarket/known_answers.rs`). No tick path and no paper order
uses it. The steps from the money are counted along the strikes the exchange
lists; a test holds them equal to brutex's own count wherever the list is an
even grid.

## What brutex has to change

For the owner to pass on. tickvault never writes to brutex.

1. **Lot sizes.**
   - Set `rust-version = "1.95"` in `crates/costs/Cargo.toml` and
     `crates/core/Cargo.toml`, and build both on Rust 1.95.0. Both now take
     1.97 from the workspace, so cargo 1.95 refuses them before compiling. The
     `greeks` crate already sets its own floor for this reason. Whether the
     code itself builds on 1.95 is not tested.
   - Decide who owns stock lot sizes. `costs` knows NIFTY and BANKNIFTY only
     (75, 50, 25, 75, 65 and 25, 15, 30, 35, 30) and refuses every other name.
     tickvault takes stock lots from Dhan's daily list. Until brutex covers
     the F&O stocks, its lots can only cross-check two indices.
2. **Ban list.**
   - Move the rule out of `crates/spikefade/src/ban.rs` into a small library
     crate with no dependencies, for example `fno_rules`, with
     `rust-version = "1.95"`. Today it sits inside a program, and cargo cannot
     depend on a program. It also reads a folder, uses process-wide counters
     and calls other `spikefade` modules.
   - Give it two plain functions: one takes the text and the date of an
     `fo_secban_DDMMYYYY.csv` file and returns the banned symbols, and one
     answers banned, not banned or no list for that day. The caller fetches
     the file and counts.
   - Make it check that the date inside the file is the date asked for. The
     comment in `ban.rs` says it must be; the code checks only the first words
     of that line.
   - Decide what a missing list means. `ban.rs` allows the trade and labels it.
     For practice trading, refusing new entries that day is safer.
   - Merge it to `main`. It exists only on `cloud/spikefade-shard-...` work
     branches.
3. **Greeks fixes that are not on `main` yet.** Later branches carry two fixes
   (D-0920 and D-0921): an overflow at absurd negative interest rates is named
   correctly, and the volatility search is exact below about 0.2%. Neither
   affects a normal NSE option. Merge them, then move the pin.
4. **Licence (optional).** `license = "UNLICENSED"` is not a licence name that
   cargo-deny can read. tickvault skips the check for crates marked
   `publish = false`. A real licence file would remove the need for that.
5. **Never rewrite `main`.** On 2026-08-07 a pinned commit was removed from
   brutex and every tickvault build stopped within 20 seconds.

## How the builds react to a git dependency

| Place | Effect |
|---|---|
| Every cargo command, in CI, deploy, the Lambda build and on the Mac | Fetches brutex from GitHub first (about 54 MB in cargo's folder), even for crates that do not use it. If the commit or the repository cannot be read, all of them fail |
| Access | brutex is public (its own README says so), so no key is needed. If it becomes private, every build machine needs a read-only key first |
| ARM release build | Plain Rust, no build script, no C. The last digits of an answer can differ between machines; the known answers allow one part in a billion |
| `cargo deny` | One allowed git address, an exact commit required, licence check skipped for `publish = false` crates only |
| `cargo audit` | Reads the lock file; finds nothing for a git crate that has no advisories |
| `rust_only_guard` | Reads package names in the lock files; `greeks` is not on its lists |
| Nightly version check | A git dependency used to stop it. It now lists one locked to an exact commit and still stops on any other |
| Fuzz and version-check workspaces | Not affected: they do not use the app crate |

## Moving the pin

A pull request from a `claude/` branch merges by itself once every check is
green, and a pin move must not. So open it as a DRAFT (a draft never merges
itself) and leave it a draft until the owner has said yes to that move.
Dependabot is told to ignore `greeks`.

1. Read the brutex changes between the two commits.
2. Change `rev` in the root `Cargo.toml` and both places in `Cargo.lock`.
3. Run the `brutex_tools` tests and `brutex_pin_guard`. A changed answer is a
   reason to stop, not to edit the known answers.
