# Changelog

## [0.3.5] - 2026-10-01

### Fixed
- Translate multipart Chat Completions messages to Responses content:
  `text` becomes `input_text` (or `output_text` for assistant history), and
  nested `image_url` becomes `input_image`
  with a flat URL and preserved image detail. Fixes vision requests returning
  HTTP 502 with the upstream `invalid_request_body` error.
- Apply the conversion to direct and fallback Responses routing, with and
  without streaming, while preserving image compression and tool history.
  Chat Completions upstream requests retain their original content format.

## [0.3.4] - 2026-09-28

### Fixed
- Route `gpt-6-sol` through `/responses`, fixing the upstream
  `unsupported_api_for_model` error exposed to clients as HTTP 502.
- Route `gpt-5.5`, `gpt-5.6-sol-fast`, `grok-4.5`, `grok-4.6`,
  `mai-code-1.1-flash`, and `mai-code-1-flash-picker` through `/responses`
  instead of the unsupported `/chat/completions` upstream endpoint.
- Retry previously unknown models through `/responses` when Copilot returns the
  `unsupported_api_for_model` error code, for both streaming and non-streaming requests.

### Deployment compatibility
- Reconcile the source with the existing 0.3.3 deployment: shared Copilot Chat
  `0.48.1` / VS Code `1.132.0` headers, GPT-5.6 Luna/Sol/Terra Responses routing,
  and non-streaming function-tool conversion used by Paperless.
- Preserve function definitions, tool choice, assistant tool calls, and tool
  results across the Chat Completions / Responses adapter.

## [0.3.1] – 2025-04-10

### Fixed
- **`/responses` content empty for reasoning models** — the `/responses` API prepends a
  `{type:"reasoning"}` item before the actual message output for chain-of-thought models.
  The parser now finds the first `{type:"message"}` item instead of blindly using `arr[0]`,
  so `choices[0].message.content` is no longer empty despite tokens being generated
- **`temperature`/`top_p` cause HTTP 400** — these parameters are not accepted by `/responses`-only
  models (`gpt-5.4-mini`, `gpt-5.3-codex`, `gpt-5.2-codex`, `goldeneye`) and are now stripped
  before forwarding to the `/responses` endpoint

## [0.3.0] – 2025-04-10

### Added
- **`/responses` API routing** — models that only support the Copilot `/responses` endpoint
  (`gpt-5.4-mini`, `gpt-5.3-codex`, `gpt-5.2-codex`, `goldeneye`) are now automatically
  routed to `/responses` and translated back to the standard OpenAI `chat/completions` format
  (both streaming and non-streaming)
- `RESPONSES_ONLY_MODELS` constant in `src/copilot.rs` documents which models need special routing
- **`max_tokens` normalisation** — incoming `max_tokens` is forwarded as `max_completion_tokens`
  for `/chat/completions` requests to match what the Copilot API expects for newer models

### Fixed
- `/responses` API enforces a minimum of 50 for `max_output_tokens`; requests with a smaller
  value are now silently clamped to 50 instead of returning a 400 error

### Changed
- `chat_completions_stream()` return type changed to `Pin<Box<dyn Stream<Item=String> + Send>>`
  to support both `/chat/completions` and `/responses` streaming code paths
- Pre-built Linux (`x86_64-unknown-linux-musl`, static) binary added to GitHub release assets

## [0.2.0] – 2026-03-20

### Added
- Complete Rust reimplementation — now the only implementation
  - `axum` HTTP server with single-threaded tokio runtime
  - GitHub OAuth Device Flow authentication
  - Copilot token exchange with auto-refresh
  - `/health`, `/v1/models`, `/v1/chat/completions` (streaming + non-streaming)
  - CORS via `tower-http`
  - `.env` file support
  - `open` browser on macOS during device flow
- Test framework: 14 unit tests + 7 integration tests with `wiremock` mock server
  - Model serialization/deserialization roundtrips
  - Config defaults and edge cases
  - Auth header generation and token caching
  - Full API integration: health, models (upstream + fallback), chat completions (stream + non-stream), error handling, CORS
- `lib.rs` / `main.rs` split for testability (`build_app()` + `new_with_base_urls()`)

### Removed
- Python implementation entirely (`src/*.py`, `pyproject.toml`, `.venv`)
- `debug_stream.py`, `test_e2e.py` (replaced by Rust integration tests)

### Changed
- Rust source moved from `rust/src/` to `src/` (top-level Cargo project)
- `daemon.sh` now includes `build` command; auto-builds if binary missing on `install`
- Release binary: 2.4 MB, stripped, LTO, ~5 MB RSS idle

## [0.1.1] – 2026-03-20

### Changed
- Replaced `uvicorn[standard]` with explicit `uvicorn` + `uvloop` + `httptools` to drop unused `watchfiles` and `websockets` dependencies (~40 MB idle RSS)
- Added `loop="uvloop"` and `workers=1` to uvicorn config for minimal resource usage
- Added `[tool.setuptools] packages = ["src"]` so the `copilot-wrapper` entry point resolves correctly

### Added
- `com.github.copilot-wrapper.plist` — macOS launchd daemon config (auto-start on login, auto-restart on crash, Nice=10, background I/O priority)
- `daemon.sh` — install/uninstall/start/stop/status/logs helper script

## [0.1.0] – 2026-03-09

### Added
- Initial release: FastAPI-based OpenAI-compatible API wrapper for GitHub Copilot
- Streaming and non-streaming chat completions via `/v1/chat/completions`
- Model listing via `/v1/models`
- GitHub OAuth Device Flow authentication
- Environment-based configuration (`.env` support)
