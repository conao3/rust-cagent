use std::ffi::OsString;
use std::fs;
use std::io::Read;

use clap::{Arg, Command, builder::ValueRange};

use super::error::{Result, parameter};

pub fn pascal_case(kebab: &str) -> String {
    kebab
        .split('-')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        })
        .collect()
}

fn expand_value<R: Read>(raw: &str, stdin: &mut R, stdin_consumed: &mut bool) -> Result<String> {
    match raw.strip_prefix("file://") {
        Some("/dev/stdin") => {
            if *stdin_consumed {
                return Err(parameter(
                    "Error parsing parameter: file:///dev/stdin can only be read once",
                ));
            }
            *stdin_consumed = true;
            let mut content = String::new();
            stdin.read_to_string(&mut content).map_err(|error| {
                parameter(format!(
                    "Error parsing parameter: Unable to load paramfile {raw}: {error}"
                ))
            })?;
            Ok(content)
        }
        Some(path) => fs::read_to_string(path).map_err(|error| {
            parameter(format!(
                "Error parsing parameter: Unable to load paramfile {raw}: {error}"
            ))
        }),
        None => Ok(raw.to_string()),
    }
}

fn find_long<'a>(root: &'a Command, command: &'a Command, name: &str) -> Option<&'a Arg> {
    command
        .get_arguments()
        .find(|arg| arg.get_long() == Some(name))
        .or_else(|| {
            root.get_arguments()
                .find(|arg| arg.is_global_set() && arg.get_long() == Some(name))
        })
}

fn value_range(arg: &Arg) -> ValueRange {
    arg.get_num_args().unwrap_or_else(|| {
        if arg.get_action().takes_values() {
            ValueRange::SINGLE
        } else {
            ValueRange::EMPTY
        }
    })
}

fn can_consume_next_value(arg: &Arg, range: ValueRange, next: &str) -> bool {
    let allow_hyphen = arg.is_allow_hyphen_values_set();
    if next == "--" && !allow_hyphen {
        return false;
    }
    if next.starts_with('-') && !allow_hyphen {
        return false;
    }
    if range.min_values() == 0 {
        return !next.starts_with('-')
            && arg
                .get_possible_values()
                .iter()
                .any(|value| value.matches(next, false));
    }
    true
}

/// Checks whether `--debug` appears in a flag position before `--`, skipping option values.
pub fn debug_requested_in(root: &Command, raw: impl IntoIterator<Item = OsString>) -> bool {
    let tokens: Vec<String> = raw
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let mut command = root;
    let mut index = 1;

    while index < tokens.len() {
        let token = &tokens[index];
        if token == "--" {
            break;
        }
        if token == "--debug" || token == "--debug=true" {
            return true;
        }
        if let Some(after_dashes) = token.strip_prefix("--") {
            if after_dashes.contains('=') {
                index += 1;
                continue;
            }
            if let Some(arg) = find_long(root, command, after_dashes) {
                let range = value_range(arg);
                let mut taken = 0;
                while range.takes_values()
                    && index + 1 < tokens.len()
                    && taken < range.max_values()
                    && can_consume_next_value(arg, range, &tokens[index + 1])
                {
                    index += 1;
                    taken += 1;
                }
            }
        } else if !token.starts_with('-')
            && let Some(subcommand) = command.find_subcommand(token)
        {
            command = subcommand;
        }
        index += 1;
    }
    false
}

/// Expands `file://` option values (reading inherited stdin once for `file:///dev/stdin`)
/// and rewrites a trailing `help` on an operation into `--help`.
pub fn prepare(root: &Command, raw: Vec<OsString>) -> Result<Vec<String>> {
    prepare_with_stdin(root, raw, std::io::stdin())
}

pub fn prepare_with_stdin<R: Read>(
    root: &Command,
    raw: Vec<OsString>,
    mut stdin: R,
) -> Result<Vec<String>> {
    let mut argv = Vec::with_capacity(raw.len());
    for token in raw {
        let token = token
            .into_string()
            .map_err(|token| parameter(format!("argument is not UTF-8: {token:?}")))?;
        argv.push(token);
    }

    let mut command = root;
    let mut path = Vec::new();
    let mut stdin_consumed = false;
    let mut index = 1;

    while index < argv.len() {
        let token = argv[index].clone();
        if token == "--" {
            break;
        }
        if let Some(after_dashes) = token.strip_prefix("--") {
            if let Some((flag_name, inline_val)) = after_dashes.split_once('=') {
                if let Some(arg) = find_long(root, command, flag_name)
                    && value_range(arg).takes_values()
                {
                    let expanded = expand_value(inline_val, &mut stdin, &mut stdin_consumed)?;
                    argv[index] = format!("--{flag_name}={expanded}");
                }
            } else if let Some(arg) = find_long(root, command, after_dashes) {
                let range = value_range(arg);
                let mut taken = 0;
                while range.takes_values()
                    && index + 1 < argv.len()
                    && taken < range.max_values()
                    && can_consume_next_value(arg, range, &argv[index + 1])
                {
                    index += 1;
                    taken += 1;
                    let expanded = expand_value(&argv[index], &mut stdin, &mut stdin_consumed)?;
                    argv[index] = expanded;
                }
            }
        } else if !token.starts_with('-') {
            if let Some(subcommand) = command.find_subcommand(&token) {
                command = subcommand;
                path.push(token);
            } else if token == "help" && !command.has_subcommands() && !path.is_empty() {
                argv[index] = "--help".to_string();
            }
        }
        index += 1;
    }

    Ok(argv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use std::io::Cursor;

    fn root_cmd() -> Command {
        let mut cmd = crate::cli::Cli::command();
        cmd.build();
        cmd
    }

    fn os_vec(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn pascal_case_joins_kebab_words() {
        assert_eq!(pascal_case("manifest-file"), "ManifestFile");
        assert_eq!(pascal_case("cc"), "Cc");
    }

    #[test]
    fn file_dev_stdin_reads_injected_reader_once_and_rejects_second_use() {
        let root = root_cmd();
        let out = prepare_with_stdin(
            &root,
            os_vec(&[
                "cagent",
                "session",
                "send-prompt",
                "--session-id",
                "s1",
                "--prompt",
                "file:///dev/stdin",
            ]),
            Cursor::new("hello from inherited stdin\nline 2"),
        )
        .expect("prepare");
        assert_eq!(out[6], "hello from inherited stdin\nline 2");

        // Inline `--prompt=file:///dev/stdin` syntax also works.
        let inline_out = prepare_with_stdin(
            &root,
            os_vec(&[
                "cagent",
                "session",
                "send-prompt",
                "--session-id=s1",
                "--prompt=file:///dev/stdin",
            ]),
            Cursor::new("inline stdin body"),
        )
        .expect("prepare inline");
        assert_eq!(inline_out[4], "--prompt=inline stdin body");

        // Second `file:///dev/stdin` in one command returns parameter error (exit code 252).
        let err = prepare_with_stdin(
            &root,
            os_vec(&[
                "cagent",
                "session",
                "send-prompt",
                "--session-id",
                "file:///dev/stdin",
                "--prompt",
                "file:///dev/stdin",
            ]),
            Cursor::new("once"),
        )
        .expect_err("double stdin must fail");
        assert_eq!(err.exit_code(), 252);
    }

    #[test]
    fn suppresses_file_expansion_in_subcommand_positions_and_after_double_dash() {
        let root = root_cmd();
        let sub_pos = prepare_with_stdin(
            &root,
            os_vec(&["cagent", "file:///definitely/not/opened"]),
            Cursor::new(""),
        )
        .expect("subcommand token must not be expanded");
        assert_eq!(sub_pos[1], "file:///definitely/not/opened");

        let after_sep = prepare_with_stdin(
            &root,
            os_vec(&[
                "cagent",
                "session",
                "list-sessions",
                "--",
                "--prompt",
                "file:///definitely/not/opened",
                "help",
            ]),
            Cursor::new(""),
        )
        .expect("tokens after -- must not be expanded or rewritten");
        assert_eq!(after_sep[5], "file:///definitely/not/opened");
        assert_eq!(after_sep[6], "help");
    }

    #[test]
    fn rewrites_leaf_help_with_global_flags_without_touching_option_values() {
        let root = root_cmd();
        let leaf_help = prepare_with_stdin(
            &root,
            os_vec(&["cagent", "session", "--output=table", "send-prompt", "help"]),
            Cursor::new(""),
        )
        .expect("leaf help");
        assert_eq!(leaf_help.last().unwrap(), "--help");

        let prompt_help = prepare_with_stdin(
            &root,
            os_vec(&[
                "cagent",
                "session",
                "send-prompt",
                "--session-id",
                "s1",
                "--prompt",
                "help",
            ]),
            Cursor::new(""),
        )
        .expect("prompt value named help");
        assert_eq!(prompt_help.last().unwrap(), "help");
    }

    #[test]
    fn debug_requested_ignores_option_values_and_double_dash_tail() {
        let root = root_cmd();
        assert!(debug_requested_in(
            &root,
            os_vec(&["cagent", "--debug", "session", "list-sessions"])
        ));
        assert!(debug_requested_in(
            &root,
            os_vec(&["cagent", "session", "list-sessions", "--debug"])
        ));
        assert!(!debug_requested_in(
            &root,
            os_vec(&[
                "cagent",
                "session",
                "send-prompt",
                "--session-id",
                "s1",
                "--prompt",
                "--debug"
            ])
        ));
        assert!(!debug_requested_in(
            &root,
            os_vec(&[
                "cagent",
                "session",
                "create-session",
                "--agent",
                "codex",
                "--initial-prompt",
                "--debug",
                "--dry-run"
            ])
        ));
        assert!(!debug_requested_in(
            &root,
            os_vec(&["cagent", "session", "list-sessions", "--", "--debug"])
        ));
    }

    #[test]
    fn file_uri_expands_local_file_and_reports_missing_file_as_252() {
        let root = root_cmd();
        let dir = tempfile::tempdir().expect("tempdir");
        let file_path = dir.path().join("prompt.txt");
        fs::write(&file_path, "loaded from disk\nsecond line").expect("write prompt");
        let uri = format!("file://{}", file_path.display());

        let out = prepare_with_stdin(
            &root,
            os_vec(&[
                "cagent",
                "session",
                "send-prompt",
                "--session-id",
                "s1",
                "--prompt",
                &uri,
            ]),
            Cursor::new(""),
        )
        .expect("prepare file uri");
        assert_eq!(out[6], "loaded from disk\nsecond line");

        let missing_uri = format!("file://{}", dir.path().join("missing.txt").display());
        let err = prepare_with_stdin(
            &root,
            os_vec(&[
                "cagent",
                "session",
                "send-prompt",
                "--session-id",
                "s1",
                "--prompt",
                &missing_uri,
            ]),
            Cursor::new(""),
        )
        .expect_err("missing paramfile must fail");
        assert_eq!(err.exit_code(), 252);
    }
}
