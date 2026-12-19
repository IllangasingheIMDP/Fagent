# Fagent

Fagent is an AI-assisted filesystem agent written in Rust. It converts a natural-language instruction into a safe, reviewable action plan, asks for your approval, and then executes the plan.

It is designed for practical local file operations with strong guardrails:
- Workspace jail by default (blocks path escape and traversal)
- Human approval gate before execution
- Action-by-action validation and interactive execution recovery
- Automatic rollback support to undo completed actions on failure
- Windows file-lock detection and actionable troubleshooting guidance
- In-terminal instruction re-planning without restarting upon failure
- Soft delete by default (trash/recycle bin) unless you opt into permanent deletion

## What Fagent Can Do

Current action kinds:
- `create_dir`
- `create_file` (text file with explicit content)
- `move_file`
- `rename_path`
- `zip_path` (create a `.zip` archive from a file or directory)
- `unzip_archive` (extract a `.zip` file into a destination directory)
- `delete_path` (to trash by default, permanent with flag)

Typical use cases:
- Organize messy folders
- Create missing project scaffolding files
- Rename or move files in bulk (via planned sequential actions)
- Clean up generated artifacts after review

## How It Works

1. You run Fagent with an instruction.
2. Fagent scans the workspace (bounded depth).
3. It sends instruction + workspace context to the selected LLM provider.
4. The model returns a JSON execution plan.
5. Fagent validates the plan against safety and consistency rules.
6. You review actions in a terminal table and choose:
	 - Approve
	 - Cancel
	 - Edit instruction
7. If approved, actions execute in order.
8. If an action fails, you can interactively choose:
	 - **Try again**: Retry starting from the failed action.
	 - **Roll back**: Automatically undo completed actions in reverse order (LIFO).
	 - **Abort**: Stop execution immediately without rollback.
9. If execution does not complete, you can edit your instruction and re-plan in-place without exiting.

## Safety Model & Error Recovery

- **Workspace jail**: Relative paths are resolved under the current working directory by default.
- **Escape protection**: Traversal and symlink escapes are blocked unless `--allow-global` is enabled.
- **Reserved name checks**: Windows device names are rejected.
- **Plan consistency checks**:
	- Required fields per action
	- Destination conflicts
	- Invalid action ordering
- **Deletion behavior**:
	- Default: route deletes to OS trash/recycle bin
	- `--permanent-delete`: permanently remove files/directories
	- Workspace-root deletion is blocked
	- Repository metadata directories such as `.git` are protected from deletion
	- Risky deletes (permanent, recursive directory, outside-workspace) require extra confirmation
- **Smart Rollback & Recovery**:
	- **Granular directory tracking**: Intermediate ancestor directories created during execution are tracked and cleaned up on rollback without affecting pre-existing folders.
	- **Reversible actions**: Reverts file/directory creation, moves/renames (with cross-device fallback), zip creation, archive extraction, and restores from OS trash where supported.
	- **Rollback error handling**: If a rollback step fails, choose to retry the step, skip it and continue rolling back remaining actions, or abort.
	- **Permanent deletion protection**: Non-reversible actions are explicitly flagged during rollback.
- **File-Lock Diagnostics**: Heuristically detects Windows file-lock conditions (OS error 32, 5, 33, sharing/lock violations) and suggests closing blocking applications or terminating processes before retrying.

## Supported Providers

- OpenAI
- Groq
- Anthropic
- Gemini
- Ollama

Default models:

- OpenAI: `gpt-4.1-mini`
- Groq: `openai/gpt-oss-120b`
- Anthropic: `claude-3-7-sonnet-latest`
- Gemini: `gemini-3.5-flash-lite`
- Ollama: `llama3.1:8b`

## Staged Agent and Model Fallback

Use `--agent` to start with a compact workspace snapshot, group read-only
inspection calls, and approve filesystem changes one stage at a time. If an
approved final stage succeeds, Fagent finishes without another model call.
Failed stages offer the existing retry, rollback, or abort choices.

Copy [fagent.example.yaml](fagent.example.yaml) to `fagent.yaml` beside
`fagent.exe` and fill in the keys you want to use. Add that directory to
`PATH`, then run Fagent from the directory you want it to work on.

```powershell
fagent --agent "Organize reports by year"
fagent --agent --provider groq "Organize reports by year"
```

Fagent finds the YAML file relative to its executable. The workspace is the
directory you ran it from. The YAML puts credentials under
`providers.<provider>.api_keys` and model details under `models.<provider>`.
Each key list is tried in order after the provider's environment variable.
Blank and unfilled placeholder keys are ignored. The OS keychain is used if
neither the environment nor the YAML supplies any keys for that provider.
Keys switch when the provider rejects a credential. Rate limits and overload
trigger model fallback.

The populated YAML contains plaintext credentials. Keep it private and use
the example file when sharing settings. The active configuration is excluded
from Fagent's file operations.

Use `--llm-config <PATH>` to override the sibling file with another YAML or
legacy JSON config. Without a sibling YAML or override, Fagent can still load
`llm.local.json` next to the user-level `config.toml`. Legacy JSON uses
`providers.<provider>.models`. Use `category: "chat"` for text models that
support native tool calls. Set `tpm_basis: "input"` for input-only token quotas.

Fagent checks credentials for each configured provider and skips unconfigured
providers. An explicitly selected model comes first, followed by any repeated
`--fallback-model PROVIDER:MODEL` options and the catalog. Within the catalog,
models from the selected provider come first. Selecting another provider
authorizes it to receive the same workspace context and conversation when
fallback is needed.

Local request counts and approximate token budgets are tracked per model for
the current CLI run. Daily estimates use a rolling 24-hour window. Missing or
`null` limits are unknown, so Fagent relies on the provider's response for
them. Rate limits, overload such as HTTP 503, timeouts, and unavailable models
can move the request to another eligible route. Fagent honors provider retry
delays and stays with a working fallback to avoid repeatedly probing a failed
model. A catalog is a routing input. Actual limits come from the
[Gemini project](https://aistudio.google.com/docs/rate-limits) or
[Groq organization](https://console.groq.com/docs/rate-limits).

## Requirements

- Rust toolchain (stable)
- Network access for cloud providers (OpenAI/Anthropic/Gemini)
- Local Ollama instance if using Ollama provider

## Build and Run

From the project root:

```bash
cargo build
```

Run in debug mode:

```bash
cargo run -- "organize files by extension"
```

Run with verbose logs:

```bash
cargo run -- --verbose "create a notes folder and move all .md files into it"
```

Build optimized binary:

```bash
cargo build --release
```

Binary locations:
- Debug: `target/debug/fagent` (or `fagent.exe` on Windows)
- Release: `target/release/fagent` (or `fagent.exe` on Windows)

## First-Time Setup

Run interactive setup:

```bash
cargo run -- setup
```

Setup flow:
- Choose default provider
- Choose default model
- Enter API key (for non-Ollama providers) with one `*` per character while typing/pasting and after submission; press `Ctrl+R` to show/hide the key and check pasted content. Empty keys and keys containing whitespace are rejected.
- API key is stored in OS keychain
- Config is written to platform config directory

Config path resolution:
- Windows: `%APPDATA%/fagent/config.toml`
- Linux/BSD: `$XDG_CONFIG_HOME/fagent/config.toml` or `$HOME/.config/fagent/config.toml`

## Authentication and Config Precedence

For cloud providers, Fagent resolves API keys in this order:
1. Environment variable
2. OS keychain entry

Environment variables:
- OpenAI: `OPENAI_API_KEY`
- Groq: `GROQ_API_KEY`
- Anthropic: `ANTHROPIC_API_KEY`
- Gemini: `GEMINI_API_KEY`
- Ollama base URL: `OLLAMA_BASE_URL` (default: `http://127.0.0.1:11434`)

Runtime provider/model selection precedence:
1. CLI flags (`--provider`, `--model`)
2. Config file defaults
3. Built-in defaults

## CLI Reference

```text
fagent [OPTIONS] <INSTRUCTION>
fagent setup
```

Options:
- `--provider <openai|groq|anthropic|gemini|ollama>`
- `--model <MODEL>`
- `--scan-depth <N>` (default: `1`)
- `--agent` enables the staged workflow
- `--max-turns <N>` limits agent model turns (default: `30`)
- `--approval-mode <auto|per-tool|per-session|per-risky-tool>` controls stage approval. Every mode except `auto` reviews each stage.
- `--llm-config <PATH>` overrides the executable's YAML config with YAML or JSON
- `--fallback-model <PROVIDER:MODEL>` adds a fallback candidate and can be repeated
- `--allow-global`
- `--permanent-delete`
- `-v, --verbose`

## Usage Examples

Create a text file via natural language:

```bash
cargo run -- "create a file docs/hello.txt with content hello world"
```

Use Gemini explicitly:

```bash
cargo run -- --provider gemini --model gemini-3.5-flash-lite "rename src/old.txt to src/new.txt"
```

Use Groq with its default `openai/gpt-oss-120b` model (set `GROQ_API_KEY` or save a key with setup):

```bash
cargo run -- --provider groq "organize reports"
```

Use Ollama with a local model:

```bash
cargo run -- --provider ollama --model llama3.1:8b "create scripts/run.bat with content @echo off"
```

## Logging and Sensitive Data

- Use `--verbose` to enable `debug`-level logs with span lifecycle event tracking for execution timing.
- Provider error mapping is sanitized to avoid leaking credential-bearing URLs in error messages.
- If you add custom logs, avoid printing secrets from headers, environment variables, or keychain values.

## Development

Run tests:

```bash
cargo test
```

Quick type and compile checks:

```bash
cargo check
```

## Project Structure

```text
src/
	cli.rs        # clap CLI definitions
	config.rs     # setup, config loading, keychain/env resolution
	context.rs    # workspace scan and compact context JSON
	executor.rs   # action execution and rollback engine
	llm/          # provider clients and prompt composition
	plan.rs       # plan schema and validation
	security.rs   # workspace jail and path safety
	ui.rs         # interactive review, recovery prompts, and result output
	main.rs       # orchestration entry point
```

## Current Limitations

- `create_file` is text-oriented (binary file generation is not modeled).
- Planning quality depends on provider/model and context depth.
- Very large workspaces are truncated in context to stay within size limits.

## Contributing

Contributions are welcome. Please open an issue or PR with:
- Clear problem statement
- Reproduction steps (if bug)
- Expected behavior
- Proposed fix and tests

## License

No license file is currently included in this repository.
