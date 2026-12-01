# Buckshot Roulette bot (macOS)

An exact solver and autoplay bot for **Buckshot Roulette's Double or Nothing** mode, in one small Rust binary
(~700 KB, ~80 MB RAM while playing, near-zero idle CPU).

- **Exact play.** Full-depth expectimax over every shell order within a load, with the dealer's real decision rules
  (taken from the game's scripts) and his private phone knowledge modelled exactly. Reloads, carried items and the
  next set's opening are valued by a precomputed table. Over 70,000 simulated kills it wins about **95%** of them.
- **Sees the game directly.** Two small Godot mods: one streams what a player can see (shells fired, items, HP, turns),
  the other clicks through the game's own buttons, only when the game shows the player's controls.
- **HUD overlay.** Best move + win chance, AUTO toggle, stop target (cashes out when reached), the name it signs the waiver
  with, current score and expected time to the target.
- **Leaderboard-safe.** When it reaches the stop target it answers "No" (cash out) and leaves the briefcase for you to
  open. The Steam leaderboard upload is skipped; achievements still unlock when you open it.

> Single-player use only. Please don't upload bot runs to the leaderboard.

## Requirements
- macOS (Apple Silicon tested), Buckshot Roulette (Steam, Windows build via a Wine/CrossOver-style wrapper), the
  BRMLNeo mod loader.
- Rust (stable) to build.

## Install
1. Build: `cargo build --release` (binary: `target/release/buckshot`).
2. Mods: zip `mods/Calc-Auto` and `mods/Calc-Probe` (each as `mods-unpacked/<name>/...`) into
   `<game folder>/mods/Calc-Auto.zip` and `Calc-Probe.zip`.
3. Put `tables/reload_v5_*.json` next to the binary (or pass `--table <file>`).

## Run
```sh
target/release/buckshot --dir ./run            # HUD + bot; logs, run_state.json, control.json live in ./run
target/release/buckshot supervise --dir ./run  # optional: keeps it running, relaunches the game if it stalls
target/release/buckshot stop --dir ./run
```
Click **AUTO** to let it play, **X** to quit everything (the supervisor stops too). Left/right-click **STOP** to raise/lower the cash-out target, **NAME** to set the
waiver name (A-Z, up to 6). Scripts can drive it with `./run/control.json`, e.g. `{"auto": true, "target": 1000000}`.

## Layout
- `crates/engine`: the solver (expectimax, dealer model, reload/carry model, table loader).
- `crates/buckshot`: game-state tracker, move picker, controller, TCP links to the mods, HUD, replay, supervisor.
- `mods/`: the two GDScript mods.
- `tables/`: the reload/carry value table the engine uses.
- `tools/reference_picker.py`: used by `buckshot replay` to compare decisions against the Python buckshotcalc picker.
