# Client attribution

Client attribution lets a CLI built on cli-engine tell the services it calls what kind of caller it is (a person at a terminal, a CI job, a script, or an AI coding agent) so usage can be understood without any telemetry channel. It adds a few tokens to the `User-Agent` header and, when an AI harness exposes a session id, one correlation header. It sends nothing to any endpoint the CLI was not already calling, writes nothing to disk, and never contacts a collector.

It is off by default. A CLI opts in with `CliConfig::with_client_attribution`. A CLI that has not opted in does no detection at all: it reads no harness environment variables and probes no filesystem paths, even for `--help`.

## What is sent

| Where | Value | When |
| --- | --- | --- |
| `User-Agent` | `<name>/<version> mode/<mode>` | Always, once enabled |
| `User-Agent` | `agent/<slug>` (for example `agent/claude-code`) | A known AI harness is detected |
| `x-client-session-id` (name configurable) | 16 hex characters: a salted SHA-256 prefix of the harness session id | The harness exposes a session id, and the user has not opted out |

`<mode>` is the first that applies: `agent` (a harness marker is present), `ci` (the `CI` variable is set to a non-blank value other than `0`, `false`, `no`, or `off`, compared case-insensitively), `interactive` (stdin and stderr are terminals), or `script` (none of the above).

An example, from a Claude Code session: `User-Agent: gddy/1.4.0 mode/agent agent/claude-code` and `x-client-session-id: 3f9a0c51d27be8a4`.

## What is not sent

The raw session id never leaves the process. Harness ids are often meaningful on the user's machine (transcript file names, resume handles), so only a one-way hash is sent. The hash is salted with the CLI's app id and the agent slug, so the same session hashes differently in different CLIs and cannot be joined across unrelated products.

No persistent identifier is created. For a person at a terminal, or any caller without a harness session id, no session header is sent at all. Nothing is stored between runs.

## Opting out

Users can drop the session header with `<APP_ID>_NO_SESSION_ID=1`, where `<APP_ID>` is the CLI's app id uppercased with non-alphanumerics replaced by `_` (`gddy` becomes `GDDY_NO_SESSION_ID`). The user-agent tokens are not affected by this variable: they describe the kind of caller in the same way the binary name and version already do. CLI authors can also disable the header entirely with `AttributionConfig::without_session_id`.

## Seeing exactly what goes out

Run a command with `--debug=transport` to print each outbound request's headers to stderr, including the user-agent and the session header. This is accurate for requests made through `HttpClient`, which applies its user-agent and default headers to the request itself before it is logged. Plain `reqwest` clients built from `transport::reqwest_client_builder()` send the same attribution headers, but their trace cannot be relied on to show them: it exists only if the CLI calls `transport::debug_log_reqwest_request` and `debug_log_reqwest_response`, and even then it records the request before `reqwest` merges the client's default headers (the user-agent and session header among them), so those can be missing from the trace while still being sent. An empty or partial trace from such a client therefore does not mean no session header was sent. To verify the effective headers of a plain client, point it at a local capture server you control.

## How detection works, and its limits

Detection reads environment variables that AI harnesses publish to the processes they launch, using the [`is-ai-agent`](https://github.com/sdairs/is-ai-agent) crate. It also checks whether a small fixed set of marker paths defined by that crate exists (currently only `/opt/.devin`, which identifies Devin). Those checks test existence only: no file contents are read and no directories are listed. It is cooperative and heuristic. A match does not prove a model issued this particular command (a human can run commands in a terminal a harness opened), and no match does not prove a human did. Treat the result as attribution to a harness, not as proof of intent. Session ids have different scopes per harness (a conversation, a thread, a single run), so the hash correlates calls within one harness only.

## Enabling it (CLI authors)

```rust
use cli_engine::{BuildInfo, CliConfig};
use cli_engine::transport::AttributionConfig;

let config = CliConfig::new("my-cli", "Team CLI", "my-cli")
    .with_build(BuildInfo::new(env!("CARGO_PKG_VERSION")))
    .with_client_attribution(
        AttributionConfig::new().with_session_header("x-my-cli-session"),
    );
```

## Limiting where attribution goes

By default attribution reaches every host those clients call: the user-agent tokens and the session header are process-wide defaults. A CLI that also talks to hosts it does not own (a presigned storage upload, a third-party identity provider) should restrict it. The engine keeps no host list; the CLI supplies the policy as a closure:

```rust
use cli_engine::transport::AttributionConfig;

let attribution = AttributionConfig::new()
    .with_host_filter(|host| host == "godaddy.com" || host.ends_with(".godaddy.com"));
```

The closure receives the destination's lowercased host without port or userinfo, and returns whether it may receive attribution. A rejected host still gets the plain `<name>/<version>` user-agent, with no `mode/` or `agent/` tokens and no session header.

The engine applies the policy wherever it knows the destination:

| Client | Checked against |
| --- | --- |
| `HttpClient` | its base URL |
| `transport::reqwest_client_builder_for(url, timeouts)` | `url` |
| OAuth token, discovery and key requests, and `ClientCredentialsInjector` | the endpoint URL |

A client from `reqwest_client_builder()` or `reqwest_client_builder_with(..)` names no destination, so once a filter is set it gets no attribution at all. Switch such clients to `reqwest_client_builder_for(base_url, ..)` to keep attribution on approved hosts. A URL that does not parse or has no host is never approved.

`transport::default_user_agent()` is destination-unaware and returns the full user-agent. A client that sets it by hand on a request to a host it does not own should use a plain user-agent instead.

The check runs once per client, against the host the client was built for. A redirect to another host is not re-checked, and the redirected request keeps the headers it was sent with, so a client that can be redirected off approved hosts should disable or constrain redirects.
