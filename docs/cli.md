# Run Tapestry from the terminal

Run commands from the repository root unless noted. Install stable Rust and Cargo:

```sh
cargo build -p tapestry-cli
target/debug/tapestry-cli --help
```

On Windows, use `target/debug/tapestry-cli.exe` (or install the binary with
`cargo install --path crates/tapestry-cli` and run `tapestry-cli` on your PATH).
Adjust the executable path if you set `CARGO_TARGET_DIR`.

## First run, no credentials

With Python 3.9+:

```sh
python3 crates/tapestry-cli/examples/local_cli.py target/debug/tapestry-cli
```

The driver creates a temporary directory, serves a scripted OpenAI-compatible
stream on loopback, and runs the real CLI with an agent that can only call
`read_file`. It checks for a model → tool → model sequence, the file contents
and final answer, and a trace received by its local OTLP receiver. Expect a
`tool call: read_file` line, `Read the local example file.` and
`Verified one loopback OTLP trace without conversation content.` The fixture
does not contact a model provider or a live MLflow instance.

## Connect a model and select tools

Create `.tapestry/config.yaml` in your task directory or home directory. Set
`base_url` to the endpoint prefix, not the full `/chat/completions` path.
Protect the file and don't check credentials into Git:

```yaml
base_url: https://api.openai.com/v1
api_key: "replace-with-your-key"
model: gpt-4o-mini
```

Optionally add `.tapestry/agents/reviewer.yaml` there:

```yaml
system_prompt: Review changes for correctness and missing tests.
allow_tools: [read_file]
```

Then, from your task directory, run:

```sh
tapestry-cli -a reviewer -p 'Read README.md and describe the setup.'
```

Without `-a`, the built-in system prompt is used. The config search order is
task directory `.tapestry`, task directory `.agents`, home `.tapestry`, then
home `.agents`. Templates use `agents/<name>.yaml` under `.tapestry` and
`<name>.yaml` under `.agents`. A template can list local skill directories
under `skills`; paths are relative to the template. The framework automatically
registers `load_skill` for configured skills; it is not an ordinary host tool.

Outside sandbox mode the built-in tools are `read_file`, `write_file`, and
`shell`. Use an explicit allowlist (or `[]` to disable ordinary tools) for
least privilege. These tools otherwise act with the user's host permissions:
the working directory is not an isolation boundary. `edit_file` is available
only with the sandbox backend. A tool call is not guaranteed merely because you
mention it in your prompt; the model chooses among the tools advertised to it.

Use `--interactive` for one question per line in a single session. EOF ends the
session. The CLI stores that session in memory, so restart starts a new
conversation. For optional history compression, for example:

```sh
tapestry-cli --interactive --memory-compression truncate \
  --memory-trigger-bytes 48000 --memory-target-bytes 24000
```

`truncate` drops old whole turns; `llm` asks the configured model to summarize
them. The trigger must be greater than the positive target. `--personal-memory`
enables an additional model request on eligible turns to extract durable user details
within the same session.

## Run host tools in a sandbox

Linux uses Bubblewrap and requires x86-64 or AArch64, `/usr/bin/bwrap`
supporting `--disable-userns`, `/usr/bin/python3`, and a host that permits
unprivileged user and network namespaces. macOS uses Seatbelt via
`/usr/bin/sandbox-exec` and Python 3 (Homebrew or `/usr/bin/python3`). Both
backends deny network access and fail closed rather than falling back to host
tools. Windows is not supported.
After building the CLI, try the same local fixture with real sandbox tools:

```sh
python3 crates/tapestry-cli/examples/local_cli.py target/debug/tapestry-cli --sandbox
```

For Rust applications, the sandbox crate has a smaller demo that uses the
public tool set directly. It reads a file, verifies the workspace cannot be
overwritten, then writes and edits a file in `/output` and reads it via the shell:

```sh
cargo run -p tapestry-sandbox --example task_files
```

Expect `Read-only workspace preserved; /output/report.txt contains ready.`
The Rust example uses temporary directories and never exposes your checkout.

For your own tasks, use a dedicated checkout or prepared copy, a trusted
absolute config directory outside the workspace, and a separate output
directory if needed. The config directory contains `config.yaml` and optionally
`agents/<name>.yaml` and the configured skills.

```sh
out=$(mktemp -d)
tapestry-cli --sandbox --sandbox-config-dir "$HOME/.tapestry" --sandbox-output "$out" \
  -p 'Summarize README.md in /output/summary.md'
```

`/workspace` is read-only unless you opt into `--sandbox-write`. `/output` is
writable when configured. On macOS, where Seatbelt does not provide mount
aliases, shell commands run with the host workspace as their current directory;
use `$TAPESTRY_WORKSPACE` and `$TAPESTRY_OUTPUT` for those paths. The file tools
continue to accept `/workspace` and `/output` on both platforms. Sandbox file
tools reject symlinks; `edit_file` replaces one exact match. Keep task
directories dedicated, disjoint and free of sensitive data. A linked Git
worktree's metadata is outside its task directory; for Git tasks use a
standalone clone. Model/API traffic (and external tools such as MCP in embedded
apps) is outside this sandbox; content read by the agent can still go to its
model.

If setup fails with `enable task sandbox`, check the OS and backend
requirements. On Linux, for example, `NETLINK_ROUTE socket: Operation not
permitted` means the environment did not allow Bubblewrap to bring up loopback
in the new network namespace. The CLI fails closed rather than falling back to
host file or shell tools.

## Export one trace per turn

Use `--trace langfuse`, `--trace mlflow`, or both flags together.

| Destination | Set in the environment |
| --- | --- |
| Langfuse | `LANGFUSE_HOST`, `LANGFUSE_PUBLIC_KEY`, `LANGFUSE_SECRET_KEY` |
| MLflow 3.6+ with SQL-backed storage | `MLFLOW_TRACKING_URI`, `MLFLOW_EXPERIMENT_ID`, and optionally `MLFLOW_TRACKING_TOKEN` |

```sh
tapestry-cli --trace mlflow -p 'Summarize this task.'
```

Use HTTPS for authenticated remote export. In the receiver, expect a turn span
and child spans for model requests and tool calls. They contain IDs, usage,
duration and outcomes, not prompt text, tool arguments, results or responses.
The CLI waits for pending exports at exit. If the CLI succeeds but no trace
arrives, look for export warnings on stderr and verify the receiver URL,
credentials and experiment ID.

See [session state](session-state.md) for the library's persistent session
options and the [architecture](architecture.md) for extension points.
