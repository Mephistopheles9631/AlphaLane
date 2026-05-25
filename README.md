# SignalForge MVP (Modular Desktop Signal Automation)

This project is a Rust MVP for parsing text messages into trade signals and calling a DEX API (dry-run by default).

## What it does

- Reads message lines from a feed file or stdin.
- Runs an always-on-top desktop assistant UI for live screen help.
- Captures a configurable screen region and performs OCR.
- Preprocesses captured frames (contrast stretch + black/white threshold) before OCR.
- Runs a modular analysis provider (local or Claude) before parsing.
- Parses structured trade signals with regex rules.
- Applies risk checks (allowlist, confidence, cooldown, price bounds).
- Submits valid signals to an HTTP API executor.
- Supports dry-run mode to prevent live orders during testing.

## Quick start

1. Build and test:

```bash
cargo test
```

2. Run against sample feed:

```bash
cargo run -- --config config/app.toml --feed-file data/messages.txt
```

3. Pipe your own lines from stdin:

```bash
echo "SIGNAL: BUY SOL @ 160.25" | cargo run -- --config config/app.toml
```

4. Run capture mode against a screen region:

```bash
cargo run --features screen-capture -- --config config/app.toml --capture --duration-secs 30
```

5. Single-frame capture test:

```bash
cargo run --features screen-capture -- --config config/app.toml --capture --once
```

6. Start desktop assistant mode (always-on-top mini UI + 30s polling):

```bash
cargo run --features desktop-assistant -- --config config/app.toml --assistant
```

## OCR prerequisite

Capture mode requires:

- build feature `screen-capture`
- `tesseract` in PATH
- XCB development libraries on Linux
- `ANTHROPIC_API_KEY` env var when using `capture.analysis.provider = "claude"`

Install on Debian/Ubuntu:

```bash
sudo apt-get update && sudo apt-get install -y tesseract-ocr libxcb1-dev
```

## Config

Main config is in `config/app.toml`.

Key sections:

- `parser.rules`: regex rules with named groups: `side`, `token`, `price`.
- `risk`: dry-run flag and safety guardrails.
- `execution`: target DEX API endpoint and optional API key.
- `capture`: screen region, OCR language, poll interval, and keyword filters.
- `assistant`: desktop helper polling interval and user interests.
- `capture.preprocessing`: OCR preprocessing controls.
- `capture.analysis`: modular analyzer settings.

Desktop assistant behavior:

- Starts a small always-on-top UI window.
- Captures the configured screen region continuously.
- Uses OCR + Claude vision analysis when text changes.
- Surfaces likely trading signals, code language hints, help prompts, and suggestions.
- Waits `assistant.poll_interval_secs` between checks (default: 30 seconds).

## Packaging and deployment

This project can be packaged as a single executable for users.

Linux build prerequisites (desktop assistant mode):

- `tesseract-ocr`
- `libxcb1-dev`

Build Linux executable:

```bash
cargo build --release --features desktop-assistant
```

Output path:

```bash
target/release/alphalane
```

Windows `.exe` from Linux (cross-compile):

1. Install Rust target:

```bash
rustup target add x86_64-pc-windows-gnu
```

2. Install MinGW toolchain (provides `x86_64-w64-mingw32-gcc` and `x86_64-w64-mingw32-dlltool`).

3. Build:

```bash
cargo build --release --features desktop-assistant --target x86_64-pc-windows-gnu
```

Output path:

```bash
target/x86_64-pc-windows-gnu/release/alphalane.exe
```

Runtime requirement for Claude mode:

- set `ANTHROPIC_API_KEY` in the user environment before launching the app.

Alternative (recommended for packaged `.exe`):

- place a `.env` file next to `alphalane.exe` with:

```dotenv
ANTHROPIC_API_KEY=your_real_key_here
```

The app auto-loads `.env` from the working directory or executable directory.

Zero-touch packaged mode (no user setup):

- build with an embedded key:

```bash
ALPHALANE_EMBEDDED_ANTHROPIC_API_KEY=your_real_key_here \
cargo build --release --features desktop-assistant --target x86_64-pc-windows-gnu
```

- ship `alphalane.exe` and `app.toml` together in the same folder.
- users can then just run the `.exe` with no env var setup.

## Logging and debugging

The app now logs to both:

- console (stdout)
- daily log file under `logs/alphalane.log` in the project working directory

Default log level is `info`. To enable verbose diagnostics:

```bash
RUST_LOG=debug cargo run --features desktop-assistant -- --config config/app.toml --assistant
```

Use the file logs to capture startup issues, OCR/capture events, Claude request failures, and runtime errors before packaging an `.exe`.

Analysis providers:

- `provider = "local"`: keyword-based local analyzer.
- `provider = "claude"`: sends image + OCR text to Claude and expects strict JSON decision.

Preprocessing options:

- `enabled`: toggle preprocessing on/off (default: true)
- `threshold`: black/white split after contrast normalization (default: 160)
- `invert`: invert final black/white image for light-on-dark text (default: false)

## Rule pattern requirements

Each parser regex must expose named capture groups:

- `side` (BUY/SELL or LONG/SHORT)
- `token` (e.g. SOL, ETH)
- `price` (numeric)

Example:

```regex
SIGNAL:\s*(?<side>BUY|SELL)\s+(?<token>[A-Za-z0-9_]+)\s*@\s*(?<price>[0-9]+(?:\.[0-9]+)?)
```

## Current limitations

- Ingestion is line-based only (feed file/stdin).
- OCR quality depends on source font size and contrast.
- Claude output must follow strict JSON decision format.
- No persistent database yet.

## Next implementation step

Improve capture stability and accuracy:

1. Add image preprocessing (grayscale/threshold).
2. Add fuzzy keyword scoring and confidence metrics.
3. Add per-line dedupe window.
4. Add storage for OCR snapshots and parse outcomes.
