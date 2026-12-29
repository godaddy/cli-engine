# cli-engine Concepts

`cli_engine` is a Rust library for building consistent CLI tools. It provides the shared framework
pieces that every command-line application needs: command registration, authentication,
authorization hooks, middleware, audit/activity hooks, structured output, schemas, guides, search,
and transport helpers.

The crate is a library. Consumer CLIs provide their own binary entrypoint and use `cli_engine` to build
the command tree and execution pipeline.

## CLI Applications

A CLI application starts with [`CliConfig`](../src/cli.rs). The config declares the root command,
build metadata, modules, global commands, auth providers, guides, views, and lifecycle hooks.

```rust
use cli_engine::{BuildInfo, Cli, CliConfig};

let cli = Cli::new(
    CliConfig::new("my-cli", "Developer tooling", "my-cli")
        .with_build(BuildInfo::new("1.2.3").with_commit("abc123").with_date("2026-05-19"))
        .with_default_auth_provider("primary"),
);
```

`Cli::new` builds a `clap::Command` tree with owned command metadata, registers global flags, mounts
modules, registers built-in commands, and prepares middleware. `Cli::execute` is the normal binary
entrypoint helper and handles process shutdown signals. Tests can call `Cli::run(args)`,
`Cli::execute_from(args, stdout, stderr)`, or inject a deterministic shutdown future with
`Cli::execute_from_until_signal`.

The builder helpers cover the common path. Direct `CliConfig` struct literals remain available for
tests and uncommon setup where setting several fields at once is clearer.

Small registration data types also have constructors so examples stay readable:

```rust
use cli_engine::{GuideEntry, HumanViewDef, TableColumn};

let guide = GuideEntry::new("deploy", "Deploy workflows", "# Deploy\n");
let view = HumanViewDef::new(
    "project:list",
    vec![
        TableColumn::new("id", "ID"),
        TableColumn::new("status", "Status"),
    ],
);
```

## Command Modules

A command module is a domain-bounded collection of CLI functionality. Modules should map to systems,
products, resource families, or team ownership boundaries. A module can provide:

- A help category.
- Command groups and commands.
- Guides.
- Human views.
- Schema registrations.

Small modules can use `Module::new` with a closure. Larger modules can implement `CommandModule` to
keep dependencies in named Rust types.

```rust
use cli_engine::{CommandModule, GroupSpec, ModuleContext, RuntimeGroupSpec};

#[derive(Debug)]
struct ProjectModule;

impl CommandModule for ProjectModule {
    fn category(&self) -> String {
        "Platform Systems".to_owned()
    }

    fn register(&self, _context: &mut ModuleContext<'_>) -> RuntimeGroupSpec {
        RuntimeGroupSpec::new(GroupSpec::new("project", "Manage projects"))
    }
}
```

`ModuleContext` gives registration code access to shared middleware, schema registration, and
human-view registration without exposing the command parser internals.

## Command Groups

Command groups are noun-based containers for commands. They establish scope and keep command trees
easy to scan:

```text
my-cli project list
|   |       |
|   |       leaf command
|   group
root CLI
```

Groups are represented by `GroupSpec` and `RuntimeGroupSpec`. Groups can contain commands and nested
groups. The framework derives colon-separated command paths such as `project:list` for policy,
authorization, audit, and metadata use.

## Commands

Commands are declared with `CommandSpec` and executed with `RuntimeCommandSpec`. The spec contains
metadata and `clap::Arg` definitions; the runtime command pairs the spec with an async handler.

```rust
use clap::Arg;
use cli_engine::{CommandResult, CommandSpec, RuntimeCommandSpec};
use serde_json::json;

let command = RuntimeCommandSpec::new(
    CommandSpec::new("list", "List projects")
        .with_system("projects-api")
        .with_default_fields("id,name,status")
        .with_arg(Arg::new("team").long("team").required(true)),
    async |_credential, args| {
        let team = args["team"].as_str().unwrap_or_default();
        Ok(CommandResult::new(json!([
            {"id": "p1", "name": "Portal", "status": "active", "team": team}
        ])))
    },
);
```

Command definitions should stay close to business logic. Use the builder methods to set optional
metadata:

### Streaming Commands

For commands that emit a sequence of progress events rather than a single result — for example, a
deploy command that streams build logs — use `RuntimeCommandSpec::new_streaming`. The handler
receives a `StreamSender` and writes individual `serde_json::Value` events. Each value is written
to stdout as a newline-delimited JSON (NDJSON) line as it arrives.

```rust
use cli_engine::{CommandSpec, RuntimeCommandSpec, StreamSender, Tier};
use serde_json::json;

RuntimeCommandSpec::new_streaming(
    CommandSpec::new("deploy", "Deploy and stream progress")
        .with_system("deploy-api")
        .with_tier(Tier::Mutate),
    |_ctx, sender: StreamSender| async move {
        sender.send(json!({ "status": "building" })).await;
        sender.send(json!({ "status": "deploying", "progress": 42 })).await;
        sender.send(json!({ "status": "done" })).await;
        Ok(())
    },
)
```

Streaming commands do not go through the normal output pipeline (filtering, field selection, `--output`).
Each event is written verbatim to the process stdout (`tokio::io::stdout()`), bypassing any custom
writer injection from `execute_from` variants. The handler and the NDJSON writer run concurrently
so the handler can keep sending while the writer flushes to stdout. If stdout is under backpressure
the bounded channel can fill and the handler will wait on `send` until the writer catches up.


- `with_long` for expanded help.
- `with_alias` for alternate group or command names.
- `hidden(true)` for groups or commands that remain runnable but are omitted from help, tree, and
  search discovery.
- `with_system` for the backend/system id used in output metadata.
- `with_default_fields` for default field projection.
- `with_auth_provider` and `with_auth_metadata` for auth selection.
- `with_tier` and `mutates` for risk and dry-run behavior.
- `with_json_schema::<T>()` for output schema registration.
- `with_arg` for command-specific `clap::Arg` values, including options and positionals.
- `with_flag` as a convenience alias when the argument is specifically a flag or option.

`RuntimeCommandSpec::new` is the common handler shape:

```rust
async fn handler(
    credential: cli_engine::CredentialResolver,
    args: cli_engine::middleware::ValueMap,
) -> cli_engine::Result<cli_engine::CommandResult> {
    // Auth is fail-closed by default: the engine resolves the credential before
    // this handler runs, so `credential.resolve().await?` here is a memoized
    // lookup. Mark the command `.auth_optional()` or `.no_auth(true)` to opt out.
    Ok(cli_engine::CommandResult::new(serde_json::json!({ "ok": true })))
}
```

Use `RuntimeCommandSpec::new_with_context` when a handler needs command path, user-supplied args, or
middleware context.

### Typed Arguments

Commands can also define arguments with `#[derive(clap::Args)]` structs instead of manual `Arg`
builders. This gives compile-time type safety from argument definition through handler consumption:

```rust
use cli_engine::{CommandResult, CommandSpec, CredentialResolver, RuntimeCommandSpec};
use serde_json::json;

#[derive(Debug, Clone, clap::Args)]
struct ListArgs {
    #[arg(long)]
    team: String,

    #[arg(long, default_value = "10")]
    limit: u32,
}

let command = RuntimeCommandSpec::new_typed::<ListArgs, _, _, _>(
    CommandSpec::from_args::<ListArgs>("list", "List projects")
        .with_system("projects-api")
        .with_default_fields("id,name,status"),
    async |_credential: CredentialResolver, args: ListArgs| {
        Ok(CommandResult::new(json!([
            {"id": "p1", "name": "Portal", "team": args.team}
        ])))
    },
);
```

`CommandSpec::from_args::<T>()` extracts argument definitions from the derive type.
`RuntimeCommandSpec::new_typed` deserializes the raw matches into the typed struct before calling
the handler. Both approaches produce equivalent runtime commands and can be mixed freely within a
module.

## Built-In Commands

The framework registers built-in commands for common CLI behavior:

| Command | Registered when | Purpose |
| --- | --- | --- |
| `help` | Always | Displays usage for root, groups, and commands. |
| `tree` | Always | Displays the full command hierarchy. |
| `completion [shell] [--install]` | Always | Prints or installs a shell completion script generated from the command tree via `clap_complete`; see [Shell Completion](completion.md). |
| `auth login` / `auth status` / `auth logout` | Auth providers are registered or a default provider is configured | Manages credentials. |
| `guide [topic]` | Guides are registered | Lists and displays embedded guides. |
| `flags list` / `flags info <key>` | Always, unless a consumer module already registers a top-level `flags` group (the built-in group yields to it) | Inspects declared feature flags and the active policy; see [Feature Flags & Stages](#feature-flags--stages). |

Application `pre_run` hooks run for executable commands, including bare command groups that render
group help, `help`, `tree`, `guide`, and auth commands. `init_deps` is narrower: it initializes
runtime dependencies for real command execution and auth provider loading, but search/schema
discovery and help-style built-ins should remain cheap and side-effect-light.

`help` walks as far as it can through the command tree, then shows that command's help. Unknown
root-level targets still report an unknown command.

## Multi-Call Dispatch (argv0)

A binary can behave differently based on the name it was invoked as (busybox/git style), via
[`CliConfig::with_argv0_alias`](../src/cli.rs) and
[`CliConfig::with_argv0_personality`](../src/cli.rs). This is opt-in and falls through to the default
CLI for any unregistered name. See [argv0 Dispatch](argv0-dispatch.md).

## Flags

Commands define their own flags with `clap::Arg`. The framework also registers global flags that
populate middleware:

| Flag | Middleware field | Default | Purpose |
| --- | --- | --- | --- |
| `--output`, `-o` | `output_format` | `json` | Output format: `json`, `human`, or `toon`. |
| `--json` | `output_format` | — | Shorthand for `--output json`. |
| `--toon` | `output_format` | — | Shorthand for `--output toon`. |
| `--human` | `output_format` | — | Shorthand for `--output human`. |
| `--verbose` | `verbose` | empty | Includes metadata; no value means `all`. |
| `--dry-run` | `dry_run` | `false` | Short-circuits mutating/destructive commands. |
| `--fields` | `fields` | empty | Selects comma-separated output fields. |
| `--filter` | `filter` | empty | JMESPath predicate evaluated against each list item. |
| `--expr` | `expr` | empty | JMESPath query evaluated against the whole result. |
| `--schema` | `schema` | `false` | Renders command schema instead of running business logic. |
| `--reason` | `reason` | empty | Reason passed to authorization, audit, and activity. Only registered when `CliConfig` has an `authz`, `auditor`, or `activity` hook configured directly (not via `init_deps`, which runs after flag registration) — apps with none of those simply don't have the flag. |
| `--timeout` | `timeout` | `0s` | Command deadline (e.g. `60s`, `5m`); default `0s` = no timeout. |
| `--debug` | `debug` | empty | Enables debug components (comma-separated patterns). Bare `--debug` enables all; a specific value uses the `=` form: `--debug=transport`, `--debug='*,-auth'`. `transport` dumps HTTP requests/responses to stderr. See [HTTP debug logging](#http-debug-logging). |

Applications can add additional global flags through `CliConfig::register_flags` and copy parsed
values into middleware through `CliConfig::apply_flags`.

`--limit`/`--offset` are not framework-global; a command only gets them by opting in:

```rust
CommandSpec::new("list", "List projects").with_pagination(PaginationConfig::new(20, 100))
```

`--limit`/`--continue` are the cursor-pagination counterpart, for a command backed by a server-maintained, forward-only cursor API — see [cursor pagination](#cursor-pagination):

```rust
CommandSpec::new("list", "List domains").with_cursor(CursorConfig::new(25, 500))
```

A command opts into exactly one of `with_pagination`/`with_cursor`, never both.

## Middleware

Command execution flows through a consistent middleware chain:

1. Resolve command metadata.
2. Resolve credentials unless the command is no-auth.
3. Run authorization if an authorizer is configured.
4. Short-circuit `--schema` or mutating `--dry-run` when applicable.
5. Run command business logic.
6. Audit and emit activity.
7. Apply the output pipeline and render success or error output.

This keeps command handlers focused on business behavior while cross-cutting concerns remain
consistent across commands.

## Metadata

Metadata controls authentication, authorization, output, audit, and activity behavior.

Command metadata includes:

- `system`: backend/system id.
- `auth_provider`: credential provider name.
- `auth_metadata`: provider-specific key/value data.
- `tier`: risk classification.
- `mutates`: dry-run prompt behavior.
- `handles_dry_run`: opts a mutating command out of the generic `--dry-run` short-circuit so its
  handler runs the preview itself; see [Risk Tiers](#risk-tiers).
- `default_fields`: default field projection.

Applications can attach `CliConfig::meta_resolver` to adjust metadata globally after command
metadata is built and before authentication, authorization, dry-run, audit, and activity run. This is useful
for central policy defaults, provider routing, or command-family metadata rules that should not be
duplicated in every command declaration.

Command paths use colon-separated names such as `project:list`. Those paths are used by policy,
authorization, audit, schemas, search, and tree output.

## Authentication

Auth providers implement the `AuthProvider` trait. Providers expose credential retrieval, login,
status, logout, and environment-listing behavior. The framework includes:

- `ExecProvider`, which invokes an external provider command using JSON stdin/stdout.
- `PkceAuthProvider` (requires the `pkce-auth` feature), a built-in browser-based OAuth 2.0 PKCE flow that manages the local callback server, opens the system browser, and persists tokens through a pluggable credential-storage backend (system keychain by default). Auth URL, token URL, and client ID can be overridden via environment variables at runtime.
- A `Dispatcher` that routes auth calls by provider name. Single-provider facades created from the
  dispatcher remain live views of the dispatcher, so transport injectors observe later provider
  registration or replacement.

Command handlers receive `Option<Credential>`. No-auth commands receive `None`.

Provider process contracts and request injectors are described in
[Authentication and Transport](auth.md).

## Credential Storage

Auth providers persist credentials through the injectable `CredentialStorage` trait (`auth::storage`), keyed by `CredentialKey { app_id, provider, env }`. Three built-in backends map to the `CredentialStore` modes:

| Mode | Backend | Behavior |
| --- | --- | --- |
| `keyring` (default) | `KeyringStorage` | System keychain only; failure is a hard error. |
| `auto` | `AutoStorage` | Keychain, with a transparent unencrypted-file fallback when the keychain backend is unavailable. |
| `file` | `FileStorage` | Never contacts the keychain; stores unencrypted JSON under the config base directory. |

`File` is the escape hatch for environments where the system keychain is unavailable or impractical (headless Linux, WSL). The selected mode is resolved with the precedence:

```text
PkceAuthProvider::with_storage / with_credential_store   (explicit, highest)
  > --credential-store flag
  > ${PREFIX}_CREDENTIAL_STORE env var
  > [credentials].store in config.toml
  > keyring (default)
```

where `${PREFIX}` is the app id uppercased with non-alphanumerics replaced by `_` (e.g. `godaddy` → `GODADDY_CREDENTIAL_STORE`). Providers resolve their backend lazily, so `--schema` and `--dry-run` build no storage and never touch the keychain. A custom backend (for example an in-memory store in tests, or a remote secret manager) can be injected with `PkceAuthProvider::with_storage`.

## Configuration File

cli-engine provides a single per-application TOML config file that **consumer CLIs share with the engine**. It lives at `<config-base>/<app_id>/config.toml`, where `<config-base>` is `$XDG_CONFIG_HOME`, `$HOME/Library/Application Support` (macOS; `$HOME/.config` if the app calls `CliConfig::with_macos_config_dir(MacosConfigDir::DotConfig)`), `$HOME/.config` (other Unix), or `%APPDATA%` (Windows). Loading is best-effort: a missing/unreadable/malformed file yields an empty config (a warning is logged for malformed) rather than failing the
command.

Engine-reserved settings live in documented top-level tables (today `[credentials]` and `[output]`); the consumer CLI owns **every other top-level table**:

```toml
[credentials]        # engine-reserved
store = "file"       # "auto" | "keyring" | "file"

[output]             # engine-reserved
format = "json"      # "json" | "human" | "toon"

[deploy]             # consumer-owned
region = "us-west"
```

`[output].format` sets the default output format for a user who never passes `--output`/`--json`/`--human`/`--toon` — useful for a user who never wants a table, or always wants one, without repeating a flag on every invocation. Precedence is `--output`/`--json`/`--human`/`--toon` flag > `${PREFIX}_OUTPUT` env var > `[output].format` in config.toml > TTY-based default (human on an interactive terminal, JSON otherwise). See `resolve_default_output_format`/`default_output_format` in the `flags` module.

### Reading config

The loaded file is exposed as a `ConfigFile` and surfaced everywhere it's useful — `toml` stays an internal detail, so access is typed:

- In command handlers: `ctx.config().section::<DeployConfig>("deploy")?`
- In module registration: `module_ctx.config().section::<T>(...)`
- Engine-reserved view: `ConfigFile::engine() -> EngineConfig`
- Whole-file into a consumer root type: `ConfigFile::deserialize::<T>()`

The file is loaded once at startup and cloned into each run's middleware, so reads are cheap.

### Writing config (`config` command group)

`CliConfig::with_config_commands()` mounts a built-in `config` group (filed under the admin help category), opt-in so it never collides with a consumer's own `config` noun:

```text
mycli config path                          # print the file path
mycli config get deploy.region             # read a key: value, source, default, description
mycli config set deploy.region us-east     # validate, set + save (mutating; --dry-run aware)
mycli config unset deploy.region           # remove a key so its default applies again (mutating; --dry-run aware)
mycli config list                          # table of every known setting, plus any other keys in the file
```

Writes preserve existing comments and formatting, and `set`/`unset` refuse to run against a config file that exists but is malformed or unreadable instead of overwriting it, while `get`/`list` report the problem instead of presenting defaults as if they were the user's settings (`config path` still works, so the file can be found and fixed). Without a registered schema (see below) `config set` is permissive: any dotted key is accepted, the value is parsed as a bool/int/float when it looks like one (else a string), and only the engine-reserved `credentials.store` and `output.format` keys are validated. Programmatically, start from `ConfigFile::try_load` (not `load`, which turns a broken file into an empty document that `save` would then write over), then `ConfigFile::set`/`unset` + `ConfigFile::save`; `ConfigSchema::set`/`unset` add the schema's validation.

### Typed settings (`CliConfig::with_config_schema`)

A CLI describes its own preferences as a plain struct and registers it. The struct's fields become keys (nested structs become dotted keys like `domain.punycode`), doc comments become descriptions, and `#[serde(default)]` supplies defaults; `config set` then parses each value as the field's declared type and rejects unknown keys.

```rust
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
struct Prefs {
    /// Show domain names in their ASCII (punycode) form.
    punycode: bool,
}

let config = CliConfig::new("my-cli", "Team CLI", "my-cli").with_config_schema::<Prefs>();
// handler: let prefs: Prefs = ctx.config().deserialize()?;
```

Registering a schema mounts the `config` group (it implies `with_config_commands`) and makes `set` strict: `my-cli config set punycode banana` and `my-cli config set punycod true` fail with a `VALIDATION_ERROR` and a `fix` (the latter with a did-you-mean), and a rejected `set` never touches the file. Values are stored as the declared type, so a `String` field set to `123` stays the string `"123"`. `config get`/`config list` report each key's `value`, `source` (`file`, `default`, or `unset`), `default`, `type`, and `description`, and `config list` also surfaces keys present in the file that the schema does not declare (stale or mistyped keys). `config set --help` lists the known settings.

For a rule across fields, build the schema yourself and add `ConfigSchema::validate_with::<Prefs>(|prefs| ...)`, then pass it to `CliConfig::with_config_schema_value`. A few things to know: field names can't contain a `.` (including via `#[serde(rename)]`) or be one of the engine's reserved tables, `credentials` and `output` (`with_config_schema` asserts both in debug builds and leaves such a key out of release builds); every field of `T` needs a default (`#[serde(default)]`), because `config set` writes one key at a time and each write must leave a file that still deserializes (`with_config_schema` asserts this in debug builds); every `set` and `unset` is checked against `T` and any `validate_with` rules before it is saved, except that an `unset` is allowed while the file is already invalid, so a broken config can be repaired; `config get`/`list` resolve a missing value against the typed settings the file currently yields, so they agree with what a handler reads; `T` should not use `#[serde(deny_unknown_fields)]` (the file also holds the engine's own tables); array and table fields are readable but not settable with `config set`; and `ConfigFile::deserialize`/`section` return an error (rather than silently reading as empty) when the file on disk was malformed, so a typo never looks like "unset".

Precedence between a flag, an environment variable, and a saved setting is the consumer's to wire up. The engine resolves it for `credentials.store` and `output.format` as described above; for a consumer setting, read the flag and environment variable first and only fall back to `ctx.config()` when neither decided.

The `config` module also exposes `load`, `resolve_credential_store`, and the pure `resolve_credential_store_with` for testing credential-store precedence without touching process state.

## Authorization

Authorization is provided by an `Authorizer` attached to middleware. The authorizer receives:

- Command path.
- Effective args.
- Optional credential.
- Reason from `--reason`.
- Risk tier.

If authorization fails, the middleware renders the error and still runs the audit/activity error
path.

## Environments

`cli_engine` provides a first-class environment system with layered resolution, a config-file layer, env-var overrides, sticky active-env persistence, and per-environment OAuth for `PkceAuthProvider`; see [Environments](environments.md) for the full reference.

## Risk Tiers

Risk tiers classify command impact:

| Tier | Meaning | Dry-run behavior |
| --- | --- | --- |
| `read` | Safe or non-mutating operation | Not short-circuited. |
| `mutate` | Creates or modifies state | Short-circuited by `--dry-run`. |
| `destructive` | Irreversibly removes or compromises state | Short-circuited by `--dry-run`. |

`CommandSpec::mutates(true)` also marks a command as dry-run promptable.

By default, a dry-run-promptable command is short-circuited generically: the handler never runs, and the engine renders a fixed `{"command": ..., "action": "dry-run: would execute"}` envelope, without triggering an auth flow. A command that wants a real, command-specific preview instead calls `CommandSpec::handles_dry_run(true)`, which skips that short-circuit and lets the handler run as normal (still subject to its declared `AuthRequirement` — e.g. a `Required` command now resolves its credential under `--dry-run` too). The handler should run its real validation unconditionally, check `CommandContext::dry_run()` to skip only the mutating step, and tag its preview result with `CommandResult::with_dry_run()` so middleware records a `dry-run` (not `ok`) audit/activity outcome and envelope.

If the dry-run branch never needs a credential (no live API call to build the preview), prefer `CommandSpec::auth_optional()` over the default `Required` and check `dry_run()` before calling `credential()`/`credential_with_scopes()` — otherwise `Required` resolves the credential (and may trigger an interactive login) before the handler even runs, purely to render a preview that never uses it. If the preview itself needs a live call to build an accurate diff, `Required` and `Optional` behave identically, so the simpler fail-closed `Required` is fine.

## Interactivity

Whether a command prompts is resolved per invocation and read in the handler with `CommandContext::is_interactive()`. Precedence is: an explicit `--interactive` or `--non-interactive` flag, then the command's `InteractivityPolicy`, then the TTY check (stdin and stderr must both be terminals). With no TTY a command is never interactive by default.

`CommandSpec::with_interactivity` sets the policy: `Inherit` (the default) follows `CliConfig::with_auto_interactive`; `DefaultOnTty` makes the command interactive by default on a terminal even when the CLI as a whole has not opted in, which suits a guided flow such as an `init` wizard; `OnRequest` makes it prompt only under `--interactive`, even when the CLI auto-detects. A `DefaultOnTty` command also gets a line in its long help saying it is interactive by default and that `--non-interactive` turns that off. The policy governs both the handler's `is_interactive()` and the engine's missing-required-argument recovery for that command.

A handler that has to ask questions starts with `ctx.require_interactive("pass --name and --env")`, which fails with a fix hint when prompting is off (no terminal, or `--non-interactive`), then asks through `ctx.prompter()`. The `Prompter` trait offers `text` (with an optional validator that re-asks on a rejected answer), `select`, `confirm` and `multi_select`. A cancelled prompt exits with code 130, the same as the engine's own missing-argument recovery.

The default prompter uses the terminal. In a test, `CliConfig::with_prompter` installs a `prompt::ScriptedPrompter` that replays a list of `prompt::Answer` values, so a prompting command runs end to end with no terminal. A prompt it has no matching answer for fails the run with a message naming the prompt, and `transcript()` returns every question asked, including the answers a validator rejected.

The engine already asks for a missing *required* arg. To also ask for an optional one in a guided run, name it with `CommandSpec::with_prompted_args(["description"])` (the arg's clap id). After a successful parse the engine asks for each named arg the user did not supply, on the command line or by environment variable, then re-parses with the answers added. A blank answer skips the arg, a flag arg is a yes/no that defaults to no, and an arg with possible values is a menu with a skip choice. Answers are checked against the arg's own value parser and asked again when clap would reject them. Nothing is asked under `--non-interactive` or without a terminal, and only args named this way are ever asked for, so a command with many optional flags is not turned into a questionnaire.

When the engine asks for a missing required arg on an ordinary command, it first prints `⚠ missing required argument(s): --name`, which suits a command the user typed incompletely. A command marked `DefaultOnTty` is meant to ask, so it prints nothing first and goes straight to its first question. A prompter can capture or restyle the warning by overriding `Prompter::notice`, and `ScriptedPrompter::notices()` returns it in a test, apart from the questions in `transcript()`.

By default a question is the arg's `--help` sentence, which describes the flag and can read oddly as a question. To ask something else, call `CommandSpec::with_arg_prompt("provider-id", "Provider ID (your domain name)")`. That text replaces the help sentence in the question for that arg only, whether the engine is asking for a missing required arg or for an optional arg named in `with_prompted_args`. `--help` and schema output keep the original help text. The engine drops a trailing `:` or `.` from your text and adds its own colon, and it appends `(optional)` for an optional arg. Registration debug-asserts that the id names one of the command's args.

For "add another" flows, `prompt::prompt_repeat(prompter, "Add a record?", "Add another?", |prompter| ...)` asks the first question, runs the closure on yes, then asks the second question until the user declines. Both questions default to no, and an error from the closure ends the loop.

## Feature Flags & Stages

Feature flags classify command readiness rather than risk. `Stage` orders `Experimental < Beta < Ga`; the default is `Ga`, so gating is opt-in — a command with no flag declaration is fully visible under every policy.

`.with_feature_flag(key, stage)` is available on `CommandSpec`, `GroupSpec`, and `Module`. A node's effective flag is its own declaration if set, else the nearest ancestor's, walking module → group → nested group → command; the nearest declaration wins. A node with no declaration anywhere in its chain resolves to `Stage::Ga` with no key, so existing commands are unaffected unless an author opts a node into a lower stage.

```rust
use cli_engine::{CommandSpec, Stage};

CommandSpec::new("preview", "Preview an upcoming feature")
    .with_feature_flag("project-preview", Stage::Experimental);
```

`Cli::add_module`/`add_module_group` resolve the cascading flag for every node while building the command tree, record each flagged node into a `FlagRegistry`, and prune any node whose effective flag isn't visible under the active `FlagPolicy`. Pruning removes the node from the tree entirely — help, `--schema`, search, and dispatch — not just from a listing. A module whose group is pruned (or otherwise not mounted) also contributes none of its guides, whether set with `Module::with_guide(s)` or `ModuleContext::add_guide(s)`, so they do not appear in `guide`, search, or help.

`FlagPolicy` has two fields: `min_stage` (the floor a node's stage must meet or exceed) and `overrides` (per-key stage substitutions, checked before `min_stage`). The policy is assembled from `CliConfig::with_min_stage`/`CliConfig::with_feature_override`, then the global `${APP_ID}_MIN_STAGE` env var override when set, then layered with the active environment's own `min_stage`/`feature_overrides` when `with_environments` is configured — each layer can loosen or tighten beyond the one before it; see [Environments](environments.md) for the environment-layer precedence and TOML shape.

The built-in `flags` command group exposes:

- `flags list` — every declared flag node (path, key, stage, effective visibility).
- `flags info <key>` — the active policy for one key plus every node that resolved to it, with `decided_by: "override"` or `"min_stage"` indicating which policy layer decided visibility.

## Output

Handlers return JSON-serializable data and a system id. Middleware wraps the result in an envelope
with data, metadata, errors, and warnings.

### next_actions

Command handlers can attach a list of follow-on command suggestions to any result using
`CommandResult::with_next_actions`. The framework includes these suggestions in the output
envelope under the `next_actions` key in JSON and TOON output formats, and renders them as a
"Next steps:" footer in human output.

```rust
use cli_engine::{CommandResult, NextAction, NextActionParam};
use serde_json::json;
use std::collections::HashMap;

Ok(CommandResult::new(json!({ "id": "app-1", "name": "my-app" }))
    .with_next_actions(vec![
        NextAction {
            command: "application info --name my-app".to_owned(),
            description: "Get full application details".to_owned(),
            params: HashMap::new(),
        },
    ]))
```

`NextAction` parameters are optional and carry `value`, `enum`, `required`, `default`, and
`description` fields. This is the primary mechanism for agent-first CLIs to tell callers what
command to run next.

### warnings

A handler that succeeds but wants the caller to know something (a partial result, a deprecated flag, a skipped item) chains `CommandResult::with_warning` once per message. The messages land in the envelope's `warnings` array in JSON and TOON output (absent when there are none) and render as a "Warnings:" block ahead of the "Next steps:" footer in human output.

```rust
Ok(CommandResult::new(json!({ "id": "app-1" }))
    .with_warning("2 of 5 regions were unreachable; results may be incomplete"))
```

### pagination

A command that opted into `--limit`/`--offset` pagination via `CommandSpec::with_pagination` gets
a top-level `pagination` field on the envelope — `total`, `offset`, `limit`, `count`, and
`has_more` — whenever pagination is actually applied (an effective `--limit` or `--offset` greater
than zero), regardless of `--verbose`. A `default_limit` of `0` ("unlimited") with neither flag
passed leaves the field absent even for a paginating command. Unlike `metadata`, this isn't
debugging output when it is present; a caller relies on it to know whether more data exists at
all. Human output merges it into
the table's row-count footer — `(N of M rows, offset O, limit L)` — rather than printing it twice;
a paginated response that doesn't render as a table (e.g. a bare array of scalars) instead gets a
standalone `Showing N of M (offset O, limit L)` line.

When `has_more` is `true`, the engine also appends a `next_actions` entry that replays the command
the user ran — including every flag they passed — with `--limit`/`--offset` updated for the next
page, so both agent callers (`next_actions[]`) and human callers (the "Next steps:" footer) get a
literal follow-up command instead of having to compute the next offset themselves.

### cursor pagination

A command that opted into `--limit`/`--continue` cursor pagination via `CommandSpec::with_cursor` gets a top-level `cursor` field on the envelope instead of `pagination` — `limit`, `count`, `total`, `remaining`, `continue_from`, `has_more`, and `self_sufficient_limit` — whenever it returned array data. Unlike `pagination`, the engine cannot compute this itself: a cursor is opaque to everything except the handler that called the backend, so `count` is the only piece the engine derives itself (the returned array's length); `limit` defaults to the parsed `--limit`, but a handler can override it via `CursorContinuation::with_limit` to report the effective page size it actually resumed with (e.g. one decoded from `continue_from` itself) — `self_sufficient_limit` is `true` exactly when a next page exists *and* that override happened (`with_limit` alone isn't enough — calling it on a completed `CursorContinuation::done()`, with no `continue_from` at all, must not claim a nonexistent token is self-sufficient), meaning `continue_from` alone is enough to resume and a replay command can omit `--limit`; `total`/`remaining`/`continue_from` come from whatever the handler reported via `CommandResult::with_cursor(CursorContinuation::more(token).with_total(n).with_remaining(n))` — or `CursorContinuation::done()` (or no call at all) to report the end of iteration. `total`/`remaining` are `None` when the backend never reports them, which a pure opaque-cursor API is not obligated to do.

Human output merges this into the table's row-count footer: `(N of M rows)` when a total is known, `(N rows, M remaining)` when only a remaining count is known, or `(N rows so far; use --limit L --continue <token> for more)` when neither is known — `--limit L` is omitted from this hint exactly when `self_sufficient_limit` is `true`, matching the `next_actions` entry below. A cursor-paginated response that doesn't render as a table gets the standalone counterpart: `Showing N of M`, `Showing N (M remaining)`, or `Showing N items so far; use --limit L --continue <token> for more` (same `--limit` omission rule).

When `continue_from` is present (`has_more`), the engine appends a `next_actions` entry replaying the command with `--continue <token>` for the next page, plus `--limit` — unless the handler's `CursorContinuation::with_limit` marked the token itself as already self-sufficient about page size, in which case `--limit` is omitted from the suggested command.

A command registers `with_pagination` or `with_cursor`, never both.

### fix

Failed commands can attach recovery guidance as a top-level `fix` on the error envelope
(omitted when absent; human output prints a `Fix:` line). Prefer this over embedding guidance in
`error.message`.

```rust
use cli_engine::CliCoreError;

Err(CliCoreError::with_fix(
    "Run `auth login` and retry.",
    CliCoreError::message("not logged in"),
))
```

Typed errors can override `DetailedError::error_fix`; `CliCoreError::with_detailed_error` preserves
it.

The output pipeline runs in this order:

1. **Filtering**: `--filter` evaluates a JMESPath predicate against each item in list data.
2. **Pagination**: `--limit` and `--offset` slice list data and attach the envelope's top-level `pagination` field (see [pagination](#pagination) above). Inert for a `with_cursor` command.
3. **Expression**: `--expr` evaluates a JMESPath query against the whole current result.
4. **Field selection**: `--fields` selects comma-separated fields and nested dot paths.
5. **Formatting**: `--output` renders `json`, `human`, or `toon`.

Examples:

```bash
my-cli project list --filter "status == 'active'"
my-cli project list --expr "[].name"
my-cli project list --expr "sort_by(@, &createdAt)"
my-cli project list --fields name,status
my-cli project list --output human
```

JSON output is the default. Human output is optimized for terminal reading. Each format has a
shorthand flag: `--json`, `--human`, and `--toon` are equivalent to `--output json`,
`--output human`, and `--output toon` respectively.

Errors are rendered through the same envelope path as successful data. Framework errors are mapped
to process exit codes by category. Callers that need a specific process status can use
`CliCoreError::with_exit_code(code, source)` so the code survives normal error wrapping. Callers
with backend-structured errors can implement `DetailedError` and wrap them with
`CliCoreError::with_detailed_error(source)` before passing them through framework chains; this
preserves error code, system, and request id in the rendered envelope. Recovery guidance belongs in
the top-level `fix` field (`CliCoreError::with_fix`, `DetailedError::error_fix`, or
`Envelope::with_fix`). Command execution wraps generic business errors with the command's configured
system, or the top-level command path when no system is configured, so error envelopes preserve the
same backend attribution as success envelopes.

### Raw output

Some commands have exactly one correct output: verbatim text. For example, a command that prints a schema definition, a config file, or another blob meant to be piped straight to a file or another tool should not be wrapped in an output envelope or reformatted. `CommandSpec::raw_output(true)` opts a command into this: its successful result skips all five pipeline steps above, instead printing the handler's
`CommandResult` data followed by exactly one trailing newline.

```rust
use cli_engine::{CommandResult, CommandSpec, RuntimeCommandSpec};
use serde_json::json;

let command = RuntimeCommandSpec::new(
    CommandSpec::new("get", "Print the schema verbatim").raw_output(true),
    async |_credential, _args| Ok(CommandResult::new(json!("type Query { ... }"))),
);
```

## Schemas

Commands can publish output schemas for help text and agent comprehension. The preferred schema path
is JSON Schema from Rust types:

```rust
use schemars::JsonSchema;
use serde::Serialize;

#[derive(Debug, Serialize, JsonSchema)]
struct Project {
    id: String,
    name: String,
    status: String,
    owner: Option<String>,
}

let spec = cli_engine::CommandSpec::new("list", "List projects")
    .with_json_schema::<Project>();
```

`--schema` returns a full JSON Schema document plus a compact field summary. Manual
`OutputSchema`/`OutputField` definitions are also available for simple schemas.

## Human Output

Human output is designed for readable terminal display:

- Custom human renderers win over generic formatting.
- Arrays of objects render as tables — with a registered view or not. A command
  with no view is conceptually a *dynamic* view: its columns are derived from
  whatever fields are present (or named in `--fields`/`default_fields`) rather
  than declared ahead of time, but selection, ordering, width-fitting, and
  hiding all work identically either way.
- Objects render as `key: value` lines.
- Mixed object/scalar arrays fall back to line-per-item rendering.
- Objects in fallback lines render as compact JSON.
- JSON numbers use `serde_json` number text.
- Table columns size to the live terminal width (falling back to a fixed 80
  columns when stdout isn't a TTY, e.g. when piped) rather than a fixed
  per-column cap. A column only shrinks below its natural width when there
  isn't enough room, and headers are never cut short.
- `TableColumn::no_truncate` opts a column out of shrinking entirely (still
  bounded by a large pathological-value safety cap) — use it for values that
  are useless when cut short, such as URLs.
- `TableColumn::align(Alignment::Right)` right-aligns a column's header and cells (the default is `Alignment::Left`) — use it for numeric or price columns so digits and decimal points line up instead of looking ragged on the left. Only affects table rendering; a property-bag `key: value` line has no column width to align against.
- A no-view (dynamic) array column auto-right-aligns without any code needed: when a field is a JSON number on every row it appears in (nulls/missing don't count against it, but any string/bool/array/object value anywhere does), that column renders right-aligned, same as if a view had called `.align(Alignment::Right)` on it. This only applies to the dynamic column catalog described above — a registered view's columns always default to `Alignment::Left` and must opt in explicitly, since a view author may have a numeric-looking field (an ID, say) that shouldn't be right-aligned.
- `TableColumn::field` supports a dotted path (`"parameters.items"`) to reach a value nested under intermediate objects — useful when a response wraps a list in a pagination/summary envelope. A literal field name containing a `.` is not addressable this way (the `.` is always read as a path separator), matching the same convention `crate::output::fields` already uses for `--fields` projection.
- `TableColumn::nested(columns)` opts a column into rendering its value as an indented child table (when the value is a list of objects) or an indented child property bag (when it's a single object), instead of the raw-JSON fallback every other column gets. It's a strict opt-in: a column with no `.nested(...)` renders exactly as before even if its runtime value happens to be list/object shaped. Nesting only applies inside an object's property bag — a row cell inside an array-of-objects table always renders as a single flat value, since a table row is one monospace line and can't itself contain a rendered sub-block. A nested child's own columns may set `.nested(...)` again for a grandchild table or property bag; the width budget and hide-before-truncate behavior below apply to every nesting level, narrowed by two spaces of indent per level.
- Hiding and truncation are convenience behaviors reserved for a *default* view — declared column order with no `--fields`, or a command's `default_fields` — because cli-engine, not the user, picked that field set, so it's also free to trim it back down to whatever fits. When the terminal is too narrow for every column in a default view, hiding a column is preferred over truncating a cell: the lowest-priority (trailing) non-essential columns — see "Column order is priority" below — are hidden one at a time until the survivors fit in full, or only one column remains. A footer names whatever got hidden and suggests `--fields`/`--json`. A similar footer appears if a cell still had to be shortened (only possible once hiding can't help further — e.g. a single remaining non-essential column whose value alone exceeds the display width). When the narrowing happened inside a `TableColumn::nested` column's own child table or property bag, the footer suggests only `--json` — `--fields` selects among top-level declared columns and can drop a nested column entirely, but can't narrow what's shown inside one.
- `TableColumn::essential(true)` exempts a column from both hiding and truncation for width, even if it alone exceeds the terminal — use it for a column a default view is useless without, e.g. a DNS record list needs `type`/`name`/`data` at minimum to mean anything. If every remaining column ends up essential and they still don't fit together, the row simply overflows the terminal rather than losing or shortening any of them. An essential column can still be dropped entirely by an explicit `--fields` selection that simply omits it — `essential` only governs the default view's trimming, not what the user explicitly asked to see.
- An *explicit* `--fields` (as opposed to a command's `default_fields` fallback) disables terminal-width-driven hiding and shrinking altogether for the columns it selects, regardless of their `essential` flag: the user named exactly what they want to see, so it's no longer cli-engine's call whether that fits — every selected column renders at its natural width, and the row overflows the terminal if it must. The `NO_TRUNCATE_MAX_WIDTH` pathological-value safety cap still applies underneath that, same as for an `essential` or `no_truncate` column — a value past that cap is still shortened, just never for terminal-width reasons. This makes `essential` purely a default-view concern; once the user has typed `--fields`, the whole selection already behaves as if every column in it were essential.
- `TableColumn::hide_when_empty(true)` leaves a column out when there is nothing to show in it, so a column that only some kinds of record use adds nothing to a listing that has none. In a table of rows it is left out when no row has a value for it; if any row has one, the column is shown and other rows are blank. In the one-value-per-line layout for a single object it is left out when the object has no value for it, instead of printing `Header: ` with nothing after it — the way to declare a nested table (`records`, `plan`) that only some results carry. A missing key, `null`, an empty string and an empty list count as no value; `0`, `false` and any list with items (even one holding only blanks, like `[null]`) are values. It trims a *default* view only: an explicit `--fields` naming the column shows it even when empty, and a column left out this way is not reported in the "hidden columns" footer, which is only for columns dropped for width. A view whose every column would be dropped keeps its declared columns.

Views can be assigned to commands. There are two ways to do it.

Assign an inline view directly to a command with `CommandSpec::with_view`:

```rust
use cli_engine::{CommandSpec, TableColumn};

let spec = CommandSpec::new("list", "List projects").with_view(vec![
    TableColumn::new("id", "ID"),
    TableColumn::new("name", "Name"),
    TableColumn::new("status", "Status"),
]);
```

Or register a shared view once on the module (or CLI) and reference it by id from
each command that should reuse it with `CommandSpec::with_view_id`:

```rust
use cli_engine::{CommandSpec, HumanViewDef, TableColumn};

// Registered on the module/CLI with `.with_view(...)`:
let shared = HumanViewDef::new(
    "projects-table",
    vec![
        TableColumn::new("id", "ID"),
        TableColumn::new("name", "Name"),
        TableColumn::new("status", "Status"),
    ],
);

// Referenced from any command that should use it:
let spec = CommandSpec::new("get", "Get a project").with_view_id("projects-table");
```

A column can nest a child table under an object field. Given a response shaped like `{ "name": "getPets", "parameters": { "items": [...], "pagination": { "total": 5, "offset": 0, "limit": 2, "count": 2, "has_more": true } } }`:

```rust
use cli_engine::{CommandSpec, TableColumn};

let spec = CommandSpec::new("get", "Get an operation").with_view(vec![
    TableColumn::new("name", "Name"),
    TableColumn::new("parameters.items", "Parameters").nested(vec![
        TableColumn::new("name", "Name"),
        TableColumn::new("in", "In"),
    ]),
]);
```

which renders as:

```
Name: getPets
Parameters:
  NAME   IN
  -----  -----
  limit  query
  id     path

  (2 of 5 rows, offset 0, limit 2)
```

That `(2 of 5 rows, ...)` footer comes from a `pagination` sibling on the object that directly holds the nested array (here, `parameters.pagination`) — the exact same `PaginationMeta` shape (`total`/`offset`/`limit`/`count`/`has_more`) `Envelope::pagination` already uses for a top-level paginated array, not a new bespoke convention: build one the same way you would for a top-level response. `render_table` renders it identically either way, using the rendered item count for the shown-row half of the footer and the sibling's `total`/`offset`/`limit` for the rest. A parent object with no `pagination` sibling — or one that doesn't deserialize as a `PaginationMeta` — renders a plain `"(N rows)"` footer, unchanged.

### Column order is priority

Column order is a priority order, most important first — put the column a reader most needs (usually an id or name) first. This drives two things: display order, and which columns survive when the terminal is too narrow to show all of them (lowest-priority, trailing non-essential columns are hidden first — see `TableColumn::essential` above for columns that should never be hidden or truncated, regardless of their priority position).

A view's *declared* order is only the fallback, though: whenever `--fields`/`default_fields` gives an explicit selection, that order wins instead — for both display and hide-priority — the same way for a view or a no-view command. `--fields` (defaulting to the command's `default_fields`) selects which fields appear and in what order: which of a view's declared columns show (a field the view doesn't declare never appears, no matter what `--fields` says — the view is a closed, complete set), or which JSON fields show when there's no view (open — whatever's named, or present, shows). So a command with a view of `id`/`name`/`status` columns and `default_fields = "id,name"` shows just those two by default, in that order; `--fields status,id` shows `status` before `id`; `--fields all` shows every declared column in its declared order. A custom view renderer receives the full payload and ignores field selection.

A user-typed `--fields` (not the `default_fields` fallback) additionally disables width-based hiding and truncation for the columns it selects: the user asked for exactly these fields, so the engine won't second-guess that by dropping or shortening one for width — the row overflows the terminal instead if it has to. `default_fields` carries no such guarantee — it's cli-engine's assumed sensible default, not something the user asked for, so hiding and truncation still apply to it the same as to a view's full declared order.

### Testing a view

Human rendering happens automatically: a command handler returns data, middleware builds the `Envelope`, and the engine picks JSON/human/TOON based on `--output`. A command module never calls a renderer itself in production code.

To check that a `TableColumn` list renders sensibly against fixture data — column order, alignment, truncation, nested tables — without running the whole CLI (auth, args, a live handler) or hand-building an `Envelope`, use `preview_human_view(data, columns)`:

```rust
use cli_engine::{TableColumn, preview_human_view};
use serde_json::json;

let columns = vec![
    TableColumn::new("name", "Name"),
    TableColumn::new("status", "Status"),
];
let rendered = preview_human_view(
    json!([{ "name": "alpha", "status": "active" }]),
    &columns,
);
assert!(rendered.starts_with("NAME"));
assert!(rendered.contains("alpha"));
```

`preview_human_view` renders exactly as a default view would — no `--fields` simulation, normal width-based hiding/truncation — since that's how a view's own columns behave on their own. It's deliberately the only column-aware renderer cli-engine exposes publicly: the lower-level renderers it delegates to are free to keep changing shape as rendering behavior evolves (as happened when `essential` and explicit-`--fields` support were added) without that becoming a breaking change for every command module's tests.

## Guides

Guides are markdown documents registered with the CLI or with modules. They document workflows,
explain command usage, and provide context to users and agents. Applications can embed guides with
their preferred Rust embedding strategy or register static guide values directly.

Use `parse_guides(path)` for guide files on disk. Use `parse_guides_from_markdown` with `(path,
bytes)` pairs for embedded guides from `include_bytes!`, `include_str!`, or a build-generated
manifest. Modules can also call `Module::with_guides_from_markdown` or
`ModuleContext::add_guides_from_markdown`.

### Rendering and authoring

For human output (the default when stdout is a terminal) `guide <topic>` renders the markdown body with `termimad`, wrapping text to the current terminal width at word boundaries. For `--output json` and `--output toon` the raw markdown body is returned unchanged, so machine-readable output stays byte-for-byte identical to the source file.

The markdown renderer is line-oriented: it preserves every newline in the source and does not join hard-wrapped lines back into a flowing paragraph. Follow these rules so guides reflow cleanly at any width:

- Write each paragraph as a single physical line. Do not hard-wrap prose at a fixed column (~80/100) — a hard-wrapped paragraph keeps its authored breaks on wide terminals and only re-wraps the leftover fragments on narrow ones. A one-line paragraph fills whatever width the reader's terminal has.
- Separate blocks (paragraphs, lists, headings) with a blank line.
- Put code inside fenced code blocks. Code is laid out verbatim, never reflowed, so it is the right place for the only line breaks that must survive as authored.
- Use `* ` for bullet lists and keep each item on a single line. A `* ` item that wraps keeps a hanging indent under its text, which is what you want.

#### Known issues

The renderer only recognizes `* `-prefixed bullets (with 0–3 leading spaces for nesting) as list items. Ordered/numbered lists (`1.`) and `-`/`+` bullets are treated as ordinary paragraphs, so when one of their items wraps, the continuation lines fall back to the left margin instead of indenting under the item text. Prefer `* ` bullets where wrapping matters; for a numbered sequence, either accept the flush-left wrap or hard-wrap the egregious items by hand. Tracked upstream at [Canop/termimad#75](https://github.com/Canop/termimad/issues/75).

## Search

`search <query...> [--scope <path>]` is a built-in command (alongside `help`, `guide`, `tree`, and `completion`) that searches command metadata, aliases, guides, and extra registered search documents (`CliConfig::with_extra_search_docs`). `<query...>` accepts multiple words without quoting (`app search deploy pipeline`); quoting still works the same way (`app search "deploy pipeline"`) since both forms are just joined with spaces. `--scope` limits results to one command subtree using the same colon-separated path form as elsewhere (`--scope domain` or `--scope domain:list`), resolving aliases the same way a real command path would; an unresolvable scope falls back to an unscoped (root) search rather than erroring.

## Transport

The transport module provides a `reqwest`-based HTTP client with:

- Auth injection.
- Builder-based default headers, user-agent, and logger support.
- JSON request/response helpers.
- Raw body helpers.
- Multipart helpers.
- ETag and `If-Match` helpers.
- GraphQL helpers.
- Retry behavior.
- Structured error preservation for output envelopes.

Auth injectors include bearer token, provider bearer, cookie, basic auth, API key, client
credentials, and no-op injectors.

Code that needs a plain `reqwest::Client` (progenitor-generated clients, hand-rolled streaming or multipart uploads) builds it from `transport::reqwest_client_builder()` instead of `reqwest::Client::builder()`. The builder comes preconfigured with the process-wide user-agent and default headers and a `TimeoutPolicy`, so identity is defined once in the engine while timeouts stay a per-situation choice. Callers layer their own settings on top.

Timeouts are a `TimeoutPolicy` value: a connect timeout and a read timeout, each `Option<Duration>` (`None` disables it). The default is a 5s connect timeout and a 30s read timeout. The read timeout resets after every successful read, but for the response headers it runs from the start of the request and upload progress does not reset it, so a request whose server responds only after a long upload needs a policy with no read timeout (`TimeoutPolicy::uploads()` is the default connect timeout with none). Because `reqwest` cannot unset a timeout once set, pick the policy when you create the builder: each call to `reqwest_client_builder_with(policy)` returns an independent builder, so a CLI with several situations (an API client, a long upload) calls it once per situation and they all share the identity. `HttpClient` takes the same type through `HttpClientBuilder::timeouts(policy)`; a client has exactly one policy, so build one client per situation.

A CLI can opt into client attribution (user-agent tokens for the kind of caller, and a hashed harness session id) with `CliConfig::with_client_attribution`. See [attribution.md](attribution.md) for exactly what is sent, how to opt out, and the limits of detection.

### HTTP debug logging

The global `--debug` flag drives transport diagnostics through the `transport` component. Bare `--debug` enables every component; to select one, use the `=` form so the value is not mistaken for the command: `--debug=transport`, or `--debug='*,-transport'` to keep everything else but silence HTTP. (As an optional-value global flag, `--debug` only attaches a space-separated value when it appears after the leaf command; before the command, write `--debug=transport`.) `flags::debug_component_enabled` parses the comma-separated pattern.

When `transport` is selected the engine publishes a process-wide `StderrTransportLogger` via `transport::set_default_transport_logger`. Every `HttpClient` built afterward inherits it as its default logger (mirroring `set_default_user_agent`), so command handlers get a curl-style request/response trace on stderr with **no per-command wiring**. A client that sets its own logger with `HttpClientBuilder::logger` still overrides the default. The logger is installed once, before the command handler runs, and shared by every client the handler builds, so all of a command's HTTP requests are logged.

Sensitive headers (`authorization`, `proxy-authorization`, `cookie`, `set-cookie`, `x-api-key`) are redacted by default. A CLI with its own secret-bearing headers — e.g. a custom API-key header an auth injector adds — registers them with `CliConfig::with_redacted_debug_headers`; matching is case-insensitive and additive (the built-in set is always redacted). Request and JSON/decode response bodies are printed in full; raw byte-download and streaming responses report only their size to avoid dumping large payloads.

For code that talks to `reqwest` directly and cannot use `HttpClient` (bare clients, or progenitor-generated clients that wrap their own `reqwest::Client`), `transport::debug_log_reqwest_request` and `transport::debug_log_reqwest_response` emit to the same global logger, so a single `--debug`-controlled trace can still cover those call sites.

Adopting `HttpClient` for a generated client is not always possible; a typed progenitor client should attach the helpers above through its own request/response hook instead. Other engine gaps that would let more bare-`reqwest` call sites migrate onto `HttpClient`: a per-request dynamic header hook (e.g. a generated `x-request-id`), an absolute-URL/no-auth request method (pre-signed uploads), an arbitrary-method escape hatch returning the raw response, and surfacing `x-request-id` from error responses into `transport::Error`.

## Contributor Model

The intended contributor workflow is:

1. Pick the module owned by your team.
2. Copy a nearby `CommandSpec` and handler.
3. Fill in the command name, help text, flags, risk tier, schema, system id, and handler logic.
4. Add focused tests for command behavior and output shape.

Command code should stay close to business logic. Shared concerns belong in framework traits,
middleware, transport helpers, output schemas, or human views.
