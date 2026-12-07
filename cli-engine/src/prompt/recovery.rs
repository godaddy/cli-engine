//! Interactive recovery from clap's missing-required-argument error, and the
//! helpers that read a clap command's argument metadata to build prompts.

use std::sync::Arc;

use super::{CANCELLED_EXIT_CODE, PromptOptions, Prompter, TextValidator, prompt_confirm};
use crate::error::CliCoreError;

/// Attempt to interactively recover from a clap `MissingRequiredArgument` error.
///
/// When the CLI is running interactively and clap reports missing required
/// arguments, this function prompts the user for each missing value (in
/// declaration order), appends them to the original args, and returns `Some`
/// with the augmented arg list so the caller can re-parse.
///
/// A text answer is checked against the argument's own value parser, so a
/// value clap would reject is explained and asked again instead of failing the
/// re-parse. A guided command ([`PromptOptions::guided`]) prints no
/// missing-argument warning and goes straight to its first question, since
/// being asked is the expected path for it. Each question uses the text set with
/// [`CommandSpec::with_arg_prompt`](crate::CommandSpec::with_arg_prompt) when
/// there is one, and the argument's `--help` sentence otherwise.
///
/// Returns `None` if recovery is not possible (non-interactive or not a
/// missing-arg error). Returns `Some(RecoveryResult::Cancelled { .. })` if
/// the user cancels mid-prompt.
///
/// # Arguments
///
/// * `prompter` — how to ask the questions
/// * `options` — how the command words and frames them
/// * `err` — the clap error from `try_get_matches_from`
/// * `original_args` — the args that were passed to clap
/// * `command` — the root `clap::Command` (for arg introspection)
/// * `app_name` — the CLI binary name (first arg)
/// * `auto_interactive` — whether the command auto-detects a TTY
pub(crate) fn try_recover_missing_args(
    prompter: &dyn Prompter,
    options: &PromptOptions,
    err: &clap::error::Error,
    original_args: &[String],
    command: &clap::Command,
    app_name: &str,
    auto_interactive: bool,
) -> Option<RecoveryResult> {
    use clap::error::{ContextKind, ContextValue, ErrorKind};

    if err.kind() != ErrorKind::MissingRequiredArgument {
        return None;
    }

    // Check interactivity from raw args (clap hasn't fully parsed yet).
    if !is_interactive_from_raw_args(original_args, auto_interactive) {
        return None;
    }

    // Extract the missing arg names from clap error context.
    let missing_names = match err.get(ContextKind::InvalidArg)? {
        ContextValue::Strings(names) => names.clone(),
        ContextValue::String(name) => vec![name.clone()],
        _ => return None,
    };

    // Resolve the leaf command from the args to get arg metadata.
    let leaf_command = resolve_leaf_command(command, original_args, app_name)?;

    // A command that is meant to ask goes straight to its first question. Any
    // other command was probably typed incompletely, so say what is missing.
    if !options.guided {
        let missing_list: Vec<String> = missing_names
            .iter()
            .map(|n| {
                if n.contains('|') {
                    format_missing_group_label(n, leaf_command)
                } else {
                    format_missing_arg_label(n, find_arg_def(leaf_command, n))
                }
            })
            .collect();
        prompter.notice(&format!(
            "\u{26a0} missing required argument(s): {}",
            missing_list.join(", ")
        ));
    }

    // Collect prompted values, respecting arg declaration order.
    let mut prompted = PromptedTokens::after_leaf(command, original_args);

    for raw_name in &missing_names {
        let selected_raw = if raw_name.contains('|') {
            let alternatives = split_missing_group_alternatives(raw_name);
            let labels: Vec<String> = alternatives
                .iter()
                .map(|alt| format_missing_arg_label(alt, find_arg_def(leaf_command, alt)))
                .collect();
            match prompter.select("Choose one of the required options:", &labels) {
                Ok(idx) => alternatives[idx].clone(),
                Err(err) => {
                    return Some(interrupted(err, app_name, &prompted.applied(original_args)));
                }
            }
        } else {
            raw_name.clone()
        };

        let arg_def = find_arg_def(leaf_command, &selected_raw);

        if let Some(arg) = arg_def
            && matches!(
                arg.get_action(),
                clap::ArgAction::SetTrue | clap::ArgAction::SetFalse
            )
        {
            // Boolean flag chosen from a required group — no value prompt needed.
            prompted.push(Some(arg), "true");
            continue;
        }

        let prompt_message = prompt_message_for(&selected_raw, arg_def, options);
        let value = match infer_and_prompt(
            prompter,
            &prompt_message,
            arg_def,
            command,
            &prompted.applied(original_args),
        ) {
            Ok(v) => v,
            Err(err) => {
                return Some(interrupted(err, app_name, &prompted.applied(original_args)));
            }
        };
        prompted.push(arg_def, &value);
    }

    Some(RecoveryResult::Recovered {
        args: prompted.applied(original_args),
    })
}

/// Maps a prompt error to a result: a cancel carries the resume command, any
/// other failure (no terminal, an exhausted script) keeps its diagnostic.
pub(super) fn interrupted(
    err: CliCoreError,
    app_name: &str,
    supplied: &[String],
) -> RecoveryResult {
    if is_cancelled(&err) {
        RecoveryResult::Cancelled {
            resume: build_resume_command(app_name, supplied.get(1..).unwrap_or_default()),
        }
    } else {
        RecoveryResult::Failed { error: err }
    }
}

/// Whether a prompt error is the user giving up (Escape or Ctrl+C).
pub(super) fn is_cancelled(err: &CliCoreError) -> bool {
    crate::error::exit_code_for_error(err) == CANCELLED_EXIT_CODE
}

/// Tokens gathered from prompts, kept apart so options can be placed before a
/// `--` separator while positional answers stay after it. Appending an option
/// after `--` would hand it to the command as positional input.
///
/// Options are inserted right after the leaf command's name rather than at the
/// end, so a variadic value list that accepts hyphenated values cannot swallow
/// them.
#[derive(Debug, Default)]
pub(super) struct PromptedTokens {
    options: Vec<String>,
    positionals: Vec<String>,
    anchor: Option<usize>,
}

impl PromptedTokens {
    /// Starts an empty set whose options will be inserted after the leaf
    /// command named in `args`.
    pub(super) fn after_leaf(root: &clap::Command, args: &[String]) -> Self {
        Self {
            anchor: leaf_end_index(root, args),
            ..Self::default()
        }
    }

    /// Records `value` as the answer for `arg` (`None` is a bare positional).
    pub(super) fn push(&mut self, arg: Option<&clap::Arg>, value: &str) {
        match arg {
            Some(arg) if arg.get_long().is_some() || arg.get_short().is_some() => {
                append_prompted_arg(&mut self.options, arg, value);
            }
            Some(arg) if takes_many(arg) => self
                .positionals
                .extend(value.split_whitespace().map(str::to_owned)),
            _ => self.positionals.push(value.to_owned()),
        }
    }

    /// `args` with these tokens added: options after the leaf command name
    /// and before any `--`, positionals last.
    pub(super) fn applied(&self, args: &[String]) -> Vec<String> {
        let mut out = args.to_vec();
        let separator = out.iter().position(|a| a == "--").unwrap_or(out.len());
        let at = self
            .anchor
            .map_or(separator, |anchor| anchor.min(separator));
        out.splice(at..at, self.options.iter().cloned());
        out.extend(self.positionals.iter().cloned());
        out
    }
}

/// Index just past the leaf command's name in `args`, if one is named.
fn leaf_end_index(root: &clap::Command, args: &[String]) -> Option<usize> {
    walk_to_leaf(root, args, root.get_name()).end
}

/// Outcome of a "did you mean X?" correction prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandCorrection {
    /// User accepted; re-dispatch with the corrected token.
    Accepted,
    /// Don't rewrite args; caller renders the error (with hint when applicable).
    Declined,
    /// User aborted (Escape or Ctrl+C).
    Cancelled,
}

/// Offer to correct an unknown command spelling. Never prompts when non-interactive;
/// interactivity follows the same raw-args rules as the engine's missing-argument recovery.
pub fn confirm_command_correction(
    args: &[String],
    suggestion: &str,
    auto_interactive: bool,
) -> CommandCorrection {
    if !is_interactive_from_raw_args(args, auto_interactive) {
        return CommandCorrection::Declined;
    }
    match prompt_confirm(&format!("Did you mean `{suggestion}`?"), true) {
        Ok(true) => CommandCorrection::Accepted,
        Ok(false) => CommandCorrection::Declined,
        Err(_) => CommandCorrection::Cancelled,
    }
}

/// Result of attempting interactive recovery for missing args.
#[derive(Debug)]
pub(crate) enum RecoveryResult {
    /// Successfully prompted for all missing values; `args` has the augmented list.
    Recovered {
        /// The augmented argument list, with prompted values filled in.
        args: Vec<String>,
    },
    /// User cancelled mid-prompt; `resume` is the command to resume with
    /// already-supplied flags.
    Cancelled {
        /// The command to resume with, including already-supplied flags.
        resume: String,
    },
    /// A prompt failed for a reason other than the user cancelling, such as
    /// there being no terminal; `error` is the original diagnostic.
    Failed {
        /// The error to render.
        error: CliCoreError,
    },
}

/// Determine interactivity from raw args (before full clap parse).
///
/// Explicit flags always win. When neither is present, falls back to TTY
/// auto-detection only if the CLI opted in via `auto_interactive`.
pub(super) fn is_interactive_from_raw_args(args: &[String], auto_interactive: bool) -> bool {
    if args.iter().any(|a| a == "--non-interactive") {
        return false;
    }
    if args.iter().any(|a| a == "--interactive") {
        return true;
    }
    auto_interactive && crate::flags::detect_interactive()
}

/// Walk the command tree to find the leaf command the user was targeting.
pub(super) fn resolve_leaf_command<'cmd>(
    root: &'cmd clap::Command,
    args: &[String],
    app_name: &str,
) -> Option<&'cmd clap::Command> {
    Some(walk_to_leaf(root, args, app_name).command)
}

/// Canonical colon-separated path of the command `args` names, such as
/// `domain:make`, or an empty string when none is named.
///
/// Uses the same argument-aware walk as recovery itself, so the settings found
/// for a command always belong to the command whose arguments are being asked
/// for. Aliases resolve to the command's own name.
pub(crate) fn leaf_command_path(root: &clap::Command, args: &[String], app_name: &str) -> String {
    walk_to_leaf(root, args, app_name).path.join(":")
}

/// What [`walk_to_leaf`] found.
struct LeafWalk<'cmd> {
    /// The deepest command named.
    command: &'cmd clap::Command,
    /// The index just past that command's name, if a subcommand is named.
    end: Option<usize>,
    /// The canonical names from the root down to `command`.
    path: Vec<String>,
}

/// Walks `args` down the command tree the way the parser does, returning the
/// deepest command named and the index just past its name (`None` when no
/// subcommand is named).
///
/// A value-taking option consumes the token after it, so `--region project
/// domain make` finds `domain make`, not the `project` that is really
/// `--region`'s value. Stops at `--` and at the first token that is not a
/// subcommand of the command reached so far.
fn walk_to_leaf<'cmd>(
    root: &'cmd clap::Command,
    args: &[String],
    app_name: &str,
) -> LeafWalk<'cmd> {
    let value_flags = crate::flags::derive_value_flags(root);
    let mut current = root;
    let mut end = None;
    let mut path = Vec::new();
    let mut index = 1;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            break;
        }
        if arg.starts_with('-') {
            // `--opt=value` carries its value; `--opt value` consumes the next token.
            let consumes_next = !arg.contains('=') && value_flags.contains(arg.as_str());
            index += if consumes_next { 2 } else { 1 };
            continue;
        }
        index += 1;
        if arg == app_name {
            continue;
        }
        match current.find_subcommand(arg) {
            Some(sub) => {
                current = sub;
                end = Some(index);
                path.push(sub.get_name().to_owned());
            }
            None => break,
        }
    }
    LeafWalk {
        command: current,
        end,
        path,
    }
}

/// Infer the prompt type from clap arg metadata and prompt accordingly.
///
/// - If the arg has `possible_values`, use a Select prompt.
/// - If the arg is boolean-like (action is SetTrue/SetFalse), use Confirm.
/// - Otherwise, use a Text prompt that rejects values clap would reject.
pub(super) fn infer_and_prompt(
    prompter: &dyn Prompter,
    message: &str,
    arg_def: Option<&clap::Arg>,
    root: &clap::Command,
    supplied: &[String],
) -> crate::Result<String> {
    if let Some(arg) = arg_def {
        // Check for possible values (enum-like).
        let possible: Vec<String> = arg
            .get_possible_values()
            .iter()
            .filter(|pv| !pv.is_hide_set())
            .map(|pv| pv.get_name().to_owned())
            .collect();

        if !possible.is_empty() {
            let idx = prompter.select(message, &possible)?;
            return Ok(possible[idx].clone());
        }

        // Check for boolean action.
        if matches!(
            arg.get_action(),
            clap::ArgAction::SetTrue | clap::ArgAction::SetFalse
        ) {
            let confirmed = prompter.confirm(message, true)?;
            return Ok(confirmed.to_string());
        }

        let validator = value_validator(arg.clone(), root.clone(), supplied.to_vec(), false);
        let message = if takes_many(arg) {
            format!(
                "{} (separate values with spaces):",
                message.trim_end_matches(':')
            )
        } else {
            message.to_owned()
        };
        return prompter.text(&message, None, Some(validator));
    }

    // Default: free text input.
    prompter.text(message, None, None)
}

/// Builds a validator that asks clap whether `arg` accepts the typed value.
///
/// It re-parses the supplied arguments plus the candidate and keeps only the
/// errors about the candidate itself. Other errors, such as further required
/// arguments still missing, are not the user's mistake in this answer.
pub(super) fn value_validator(
    arg: clap::Arg,
    root: clap::Command,
    supplied: Vec<String>,
    allow_blank: bool,
) -> TextValidator {
    Arc::new(move |input: &str| {
        if input.is_empty() {
            return if allow_blank {
                Ok(())
            } else {
                Err("A value is required.".to_owned())
            };
        }
        match answer_problem(&arg, &root, &supplied, input) {
            Some(problem) => Err(problem),
            None => Ok(()),
        }
    })
}

/// Why clap would refuse `input` as the answer for `arg`, or `None` when it
/// would accept it.
///
/// Re-parses `supplied` plus the answer. Required arguments that were already
/// missing before the answer are tolerated, since they may simply not have
/// been asked for yet. Anything else is the answer's fault: a parse failure
/// (including an answer that reads as a flag or `--help`), a requirement the
/// answer introduces, the answered argument still being unset, or the answer
/// landing in a different argument than the one asked about.
pub(super) fn answer_problem(
    arg: &clap::Arg,
    root: &clap::Command,
    supplied: &[String],
    input: &str,
) -> Option<String> {
    use clap::error::ErrorKind;

    if smuggles_option(arg, input) {
        return Some("A value cannot start with '-' here.".to_owned());
    }
    let mut tokens = PromptedTokens::after_leaf(root, supplied);
    tokens.push(Some(arg), input);
    match root.clone().try_get_matches_from(tokens.applied(supplied)) {
        Ok(matches) => {
            (!populated(&matches, arg)).then(|| "That value could not be applied.".to_owned())
        }
        Err(error) => match error.kind() {
            ErrorKind::MissingRequiredArgument => missing_problem(&error, arg, root, supplied),
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                Some("That is not a valid value.".to_owned())
            }
            _ => Some(first_line(&error.render().to_string())),
        },
    }
}

/// Whether `arg` was set from the command line in a successful parse.
///
/// An argument the matched command does not define counts as not populated.
/// clap reports that case as an error in debug builds but as plain "absent" in
/// release builds, so both are treated as absent here and the answer is
/// refused the same way in either profile.
pub(super) fn populated(matches: &clap::ArgMatches, arg: &clap::Arg) -> bool {
    let leaf = crate::command::leaf_matches(matches);
    let id = arg.get_id().as_str();
    // Check presence first: `value_source` panics on an unknown id in debug builds.
    matches!(leaf.try_contains_id(id), Ok(true))
        && leaf.value_source(id) == Some(clap::parser::ValueSource::CommandLine)
}

/// Judges a missing-required-argument failure after an answer: only
/// requirements that were already pending are the user's to fill in later.
fn missing_problem(
    error: &clap::error::Error,
    arg: &clap::Arg,
    root: &clap::Command,
    supplied: &[String],
) -> Option<String> {
    let leaf = resolve_leaf_command(root, supplied, root.get_name())?;
    let after = missing_ids(error, leaf);
    let before = root
        .clone()
        .try_get_matches_from(supplied)
        .err()
        .map(|error| missing_ids(&error, leaf))
        .unwrap_or_default();

    if after.iter().any(|id| id == arg.get_id().as_str()) {
        return Some("A value is required.".to_owned());
    }
    after
        .iter()
        .any(|id| !before.contains(id))
        .then(|| "That answer also needs other options to be given.".to_owned())
}

/// Ids of the arguments a missing-required-argument error names.
fn missing_ids(error: &clap::error::Error, leaf: &clap::Command) -> Vec<String> {
    use clap::error::{ContextKind, ContextValue};

    let names = match error.get(ContextKind::InvalidArg) {
        Some(ContextValue::Strings(names)) => names.clone(),
        Some(ContextValue::String(name)) => vec![name.clone()],
        _ => return Vec::new(),
    };
    names
        .iter()
        .map(|name| {
            find_arg_def(leaf, name).map_or_else(|| name.clone(), |arg| arg.get_id().to_string())
        })
        .collect()
}

/// The first line of a clap error, without its `error:` prefix.
pub(super) fn first_line(rendered: &str) -> String {
    let line = rendered.lines().next().unwrap_or_default();
    line.trim_start_matches("error:").trim().to_owned()
}

/// Strip clap decoration from a single token (`--team-name` → `team-name`,
/// `<domain>` → `domain`). Does not mangle clap's `flag <VALUE>` form.
pub(super) fn strip_arg_decoration(raw: &str) -> &str {
    let stripped = raw.trim_start_matches('-');
    if stripped.starts_with('<') && stripped.ends_with('>') && stripped.len() > 2 {
        return &stripped[1..stripped.len() - 1];
    }
    if stripped.starts_with('[') && stripped.ends_with(']') && stripped.len() > 2 {
        return &stripped[1..stripped.len() - 1];
    }
    stripped
}

/// Lookup key for a clap missing-arg identifier (`tld <TLD>` → `tld`).
pub(super) fn missing_arg_lookup_key(raw: &str) -> &str {
    let stripped = raw.trim_start_matches('-');
    strip_arg_decoration(stripped.split_whitespace().next().unwrap_or(stripped))
}

pub(super) fn find_arg_def<'cmd>(
    command: &'cmd clap::Command,
    raw_name: &str,
) -> Option<&'cmd clap::Arg> {
    // A variadic positional is labelled `<files>...`; drop the marker so it
    // resolves like any other positional.
    let raw_name = raw_name.trim_end_matches("...");
    let clean_name = missing_arg_lookup_key(raw_name);
    // clap writes a positional as `<name>` (`<START> <END>` when it takes
    // several values), an option as `--name <VALUE>` or `-n <VALUE>`, and a
    // required group with its members joined by `|`. So a label that opens with
    // `<` and has no `|` is a positional. Look only among that kind, or a
    // positional whose value name matches an unrelated option's id would be
    // mistaken for the option.
    let positional = {
        let trimmed = raw_name.trim();
        trimmed.starts_with('<') && !trimmed.contains('|')
    };
    let candidates = || {
        command
            .get_arguments()
            .filter(move |a| a.is_positional() == positional)
    };
    // Exact matches win, by id or long name and then by short flag. Matching
    // on the value name is only a fallback, because unrelated flags often
    // share one (`--provider-name <NAME>` and `--service-name <NAME>`, or
    // `-p <NAME>` and `-s <NAME>`), and taking the first such flag would
    // prompt for, and set, the wrong one.
    let short = {
        let mut chars = clean_name.chars();
        match (chars.next(), chars.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        }
    };
    candidates()
        .find(|a| {
            a.get_id().as_str() == clean_name || a.get_long().is_some_and(|l| l == clean_name)
        })
        .or_else(|| short.and_then(|short| candidates().find(|a| a.get_short() == Some(short))))
        .or_else(|| {
            candidates().find(|a| {
                a.get_value_names().is_some_and(|vn| {
                    vn.iter().any(|v| {
                        v.eq_ignore_ascii_case(strip_arg_decoration(
                            raw_name.split_whitespace().nth(1).unwrap_or(raw_name),
                        ))
                    })
                })
            })
        })
}

pub(super) fn format_missing_arg_label(raw_name: &str, arg_def: Option<&clap::Arg>) -> String {
    if let Some(arg) = arg_def {
        if let Some(long) = arg.get_long() {
            return format!("--{long}");
        }
        if let Some(help) = arg.get_help() {
            return help.to_string().trim_end_matches('.').to_owned();
        }
    }
    if let Some(value_name) = extract_value_name_suffix(raw_name) {
        return value_name;
    }
    missing_arg_lookup_key(raw_name).replace('-', " ")
}

pub(super) fn extract_value_name_suffix(raw_name: &str) -> Option<String> {
    let stripped = raw_name.trim_start_matches('-');
    let (_, value) = stripped.split_once(' ')?;
    Some(strip_arg_decoration(value).to_owned())
}

/// Split clap's combined missing-arg group identifier into individual alternatives.
///
/// Clap reports required `ArgGroup`s as a single token such as
/// `<--a <a>|--b <b>>` or `<--one|--two>`.
pub(super) fn split_missing_group_alternatives(raw_name: &str) -> Vec<String> {
    let trimmed = raw_name.trim();
    let inner = trimmed
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(trimmed);
    if !inner.contains('|') {
        return vec![raw_name.to_owned()];
    }
    inner
        .split('|')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(super) fn format_missing_group_label(raw_name: &str, command: &clap::Command) -> String {
    let labels: Vec<String> = split_missing_group_alternatives(raw_name)
        .iter()
        .map(|alt| format_missing_arg_label(alt, find_arg_def(command, alt)))
        .collect();
    format!("one of: {}", labels.join(", "))
}

pub(super) fn append_prompted_arg(prompted_args: &mut Vec<String>, arg: &clap::Arg, value: &str) {
    // A short-only option is addressed as `-d`, a positional by its value alone.
    let flag = match (arg.get_long(), arg.get_short()) {
        (Some(long), _) => Some(format!("--{long}")),
        (None, Some(short)) => Some(format!("-{short}")),
        (None, None) => None,
    };
    let Some(flag) = flag else {
        prompted_args.push(value.to_owned());
        return;
    };
    if matches!(
        arg.get_action(),
        clap::ArgAction::SetTrue | clap::ArgAction::SetFalse
    ) {
        // Boolean flags: clap expects the flag alone, no value.
        if value == "true" {
            prompted_args.push(flag);
        }
    } else if arg.is_require_equals_set() {
        // `--opt value` is rejected for these; they must be written `--opt=value`.
        prompted_args.push(format!("{flag}={value}"));
    } else if takes_many(arg) {
        // One answer supplies every value, separated by spaces.
        prompted_args.push(flag);
        prompted_args.extend(value.split_whitespace().map(str::to_owned));
    } else {
        prompted_args.push(flag);
        prompted_args.push(value.to_owned());
    }
}

/// Whether splitting `input` for a multi-value `arg` would let a token read as
/// another option, such as answering `1 --force` and switching `--force` on.
///
/// clap only treats a leading-hyphen token as a value when the argument says
/// so, so the same rule applies here: every token must be a value of `arg`.
fn smuggles_option(arg: &clap::Arg, input: &str) -> bool {
    if !takes_many(arg) || arg.is_allow_hyphen_values_set() {
        return false;
    }
    let negative_ok = arg.is_allow_negative_numbers_set();
    input.split_whitespace().any(|token| {
        token.len() > 1 && token.starts_with('-') && !(negative_ok && token.parse::<f64>().is_ok())
    })
}

/// Whether `arg` takes several separate values on the command line, so one
/// typed answer has to be split into several tokens to satisfy it.
pub(super) fn takes_many(arg: &clap::Arg) -> bool {
    arg.get_num_args()
        .is_some_and(|range| range.max_values() > 1)
}

/// Normalize prompt/help text and append a single trailing colon.
pub(super) fn normalize_prompt_base(text: &str) -> String {
    let trimmed = text.trim_end_matches('.').trim_end();
    if trimmed.ends_with(':') {
        trimmed.to_owned()
    } else {
        format!("{trimmed}:")
    }
}

/// The question for `arg_def`: the text its command set for it, if any, else
/// the one built from its `--help` sentence.
pub(super) fn prompt_message_for(
    raw_name: &str,
    arg_def: Option<&clap::Arg>,
    options: &PromptOptions,
) -> String {
    match arg_def.and_then(|arg| options.prompt_for(arg.get_id().as_str())) {
        Some(text) => normalize_prompt_base(text),
        None => format_prompt_message(raw_name, arg_def),
    }
}

/// Format a human-friendly prompt message from a raw clap arg identifier.
pub(super) fn format_prompt_message(raw_name: &str, arg_def: Option<&clap::Arg>) -> String {
    let base = if let Some(arg) = arg_def
        && let Some(help) = arg.get_help().map(|s| s.to_string())
    {
        help.trim_end_matches('.').to_owned()
    } else if let Some(value_name) = extract_value_name_suffix(raw_name) {
        value_name
    } else {
        missing_arg_lookup_key(raw_name).replace('-', " ")
    };
    normalize_prompt_base(&base)
}

/// Build a resume command string from the already-supplied args.
///
/// Shows the user what to run to continue where they left off. Each word is
/// shell-quoted, so an answer such as `hello world` stays one argument when the
/// command is copied.
pub fn build_resume_command(app_name: &str, supplied_args: &[String]) -> String {
    std::iter::once(app_name)
        .chain(supplied_args.iter().map(String::as_str))
        .map(crate::cli::quote_pagination_value)
        .collect::<Vec<_>>()
        .join(" ")
}
