//! Pure-`std` CLI argument parser shared across scootie applets.

use std::borrow::Cow;
use std::fmt;
use std::path::Path;
use std::str::FromStr;

/// Extract the display program name (basename of `args[0]`), falling back to
/// `fallback` when `args` is empty or has no valid filename component.
pub fn prog_name(args: &[String], fallback: &str) -> String {
    args.first()
        .and_then(|a| Path::new(a).file_name())
        .and_then(|f| f.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

/// Token yielded by [`Parser::next_arg`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Arg<'a> {
    /// A flag name (e.g. `"--socket"`). When `allow_single_dash(true)` is set,
    /// single-dash multi-char flags like `"-socket"` are normalized to `"--socket"`.
    Flag(Cow<'a, str>),
    /// A positional argument (or any token appearing after `--`).
    Positional(&'a str),
}

/// Error returned by [`Parser`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgError {
    /// `-h` or `--help` (or `-help` with `allow_single_dash(true)`) was seen before `--`.
    Help,
    /// A flag requiring a value had no inline `=value` and no following argument.
    MissingValue(String),
    /// A flag value failed parsing (e.g. invalid integer or boolean).
    InvalidValue {
        flag: String,
        value: String,
        detail: String,
    },
    /// Unrecognized flag.
    UnknownFlag(String),
    /// Unexpected positional argument.
    UnexpectedPositional(String),
}

impl fmt::Display for ArgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Help => f.write_str("help requested"),
            Self::MissingValue(flag) => write!(f, "missing value for {flag}"),
            Self::InvalidValue {
                flag,
                value,
                detail,
            } => write!(f, "invalid value {value:?} for {flag}: {detail}"),
            Self::UnknownFlag(flag) => write!(f, "unknown flag {flag:?}"),
            Self::UnexpectedPositional(arg) => write!(f, "unexpected argument {arg:?}"),
        }
    }
}

impl std::error::Error for ArgError {}

/// Outcome of high-level CLI helpers such as [`parse_socket_only`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseOutcome<T> {
    Parsed(T),
    Help,
    Error(String),
}

/// Stateful, allocation-light CLI option parser.
pub struct Parser<'a> {
    args: &'a [String],
    pos: usize,
    inline_val: Option<&'a str>,
    last_flag: String,
    after_double_dash: bool,
    allow_single_dash: bool,
}

impl<'a> Parser<'a> {
    /// Create a parser over option tokens (typically `&argv[1..]`).
    pub fn new(args: &'a [String]) -> Self {
        Self {
            args,
            pos: 0,
            inline_val: None,
            last_flag: String::new(),
            after_double_dash: false,
            allow_single_dash: false,
        }
    }

    /// Create a parser from full `argv`, skipping `argv[0]`.
    pub fn from_argv(argv: &'a [String]) -> Self {
        Self::new(argv.get(1..).unwrap_or(&[]))
    }

    /// Enable Go-style single-dash long flags (`-foo v`, `-foo=v`, `-help`).
    pub fn allow_single_dash(mut self, allow: bool) -> Self {
        self.allow_single_dash = allow;
        self
    }

    /// Return the next flag or positional token, stopping at end of input.
    ///
    /// Handles `--flag=value`, `--` end-of-options, and `-h`/`--help` anywhere
    /// before `--`.
    pub fn next_arg(&mut self) -> Result<Option<Arg<'a>>, ArgError> {
        if let Some(leftover) = self.inline_val.take() {
            return Err(ArgError::InvalidValue {
                flag: self.last_flag.clone(),
                value: leftover.to_string(),
                detail: "flag does not take a value".to_string(),
            });
        }
        loop {
            let Some(tok) = self.args.get(self.pos).map(String::as_str) else {
                return Ok(None);
            };
            self.pos += 1;
            if self.after_double_dash {
                return Ok(Some(Arg::Positional(tok)));
            }
            if tok == "--" {
                self.after_double_dash = true;
                continue;
            }
            if tok == "-h" || tok == "--help" || (self.allow_single_dash && tok == "-help") {
                return Err(ArgError::Help);
            }
            if tok.starts_with("--") {
                let (flag, val) = match tok.split_once('=') {
                    Some((f, v)) => (f, Some(v)),
                    None => (tok, None),
                };
                self.inline_val = val;
                self.last_flag.clear();
                self.last_flag.push_str(flag);
                return Ok(Some(Arg::Flag(Cow::Borrowed(flag))));
            }
            if tok.starts_with('-') && tok.len() > 1 {
                if self.allow_single_dash {
                    let (raw, val) = match tok.split_once('=') {
                        Some((f, v)) => (f, Some(v)),
                        None => (tok, None),
                    };
                    if raw == "-h" || raw == "-help" {
                        return Err(ArgError::Help);
                    }
                    let normalized = format!("-{raw}");
                    self.inline_val = val;
                    self.last_flag.clone_from(&normalized);
                    return Ok(Some(Arg::Flag(Cow::Owned(normalized))));
                }
                let (flag, val) = match tok.split_once('=') {
                    Some((f, v)) => (f, Some(v)),
                    None => (tok, None),
                };
                self.inline_val = val;
                self.last_flag.clear();
                self.last_flag.push_str(flag);
                return Ok(Some(Arg::Flag(Cow::Borrowed(flag))));
            }
            return Ok(Some(Arg::Positional(tok)));
        }
    }

    /// Consume the value for `flag` (inline `=value` or the next argv token).
    pub fn take_value(&mut self, flag: &str) -> Result<String, ArgError> {
        if let Some(v) = self.inline_val.take() {
            return Ok(v.to_string());
        }
        let Some(next) = self.args.get(self.pos) else {
            return Err(ArgError::MissingValue(flag.to_string()));
        };
        self.pos += 1;
        Ok(next.clone())
    }

    /// Consume and parse a typed value for `flag`.
    pub fn take_parsed<T>(&mut self, flag: &str) -> Result<T, ArgError>
    where
        T: FromStr,
        T::Err: fmt::Display,
    {
        let raw = self.take_value(flag)?;
        raw.parse::<T>().map_err(|e| ArgError::InvalidValue {
            flag: flag.to_string(),
            value: raw,
            detail: e.to_string(),
        })
    }

    /// Consume a boolean flag (`--flag`, `--flag=true`, or `--flag=false`).
    /// Rejects any other inline `=value`.
    pub fn take_bool(&mut self, flag: &str) -> Result<bool, ArgError> {
        match self.inline_val.take() {
            None | Some("true") => Ok(true),
            Some("false") => Ok(false),
            Some(other) => Err(ArgError::InvalidValue {
                flag: flag.to_string(),
                value: other.to_string(),
                detail: "expected 'true' or 'false'".to_string(),
            }),
        }
    }

    /// Discard any unconsumed inline value and construct [`ArgError::UnknownFlag`].
    pub fn unknown_flag(&mut self, flag: &str) -> ArgError {
        self.inline_val = None;
        ArgError::UnknownFlag(flag.to_string())
    }
}

/// Parse an applet argv that accepts only `--socket PATH` (plus `-h`/`--help`).
///
/// Resolves the default socket from `env_var` (if set and non-empty) or
/// [`crate::DEFAULT_SOCKET`].
pub fn parse_socket_only(
    args: &[String],
    prog_fallback: &str,
    env_var: Option<&str>,
    help_text: &str,
) -> ParseOutcome<String> {
    let prog = prog_name(args, prog_fallback);
    let mut socket = env_var
        .and_then(|k| std::env::var(k).ok())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| crate::DEFAULT_SOCKET.to_string());
    let mut parser = Parser::from_argv(args);
    loop {
        match parser.next_arg() {
            Ok(None) => return ParseOutcome::Parsed(socket),
            Ok(Some(Arg::Flag(flag))) => match flag.as_ref() {
                "--socket" => match parser.take_value("--socket") {
                    Ok(v) => socket = v,
                    Err(e) => return ParseOutcome::Error(format!("{prog}: {e}\n{help_text}")),
                },
                other => {
                    let err = parser.unknown_flag(other);
                    return ParseOutcome::Error(format!("{prog}: {err}\n{help_text}"));
                }
            },
            Ok(Some(Arg::Positional(p))) => {
                let err = ArgError::UnexpectedPositional(p.to_string());
                return ParseOutcome::Error(format!("{prog}: {err}\n{help_text}"));
            }
            Err(ArgError::Help) => return ParseOutcome::Help,
            Err(e) => return ParseOutcome::Error(format!("{prog}: {e}\n{help_text}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn prog_name_uses_basename_or_fallback() {
        assert_eq!(
            prog_name(&argv(&["/usr/bin/scootie-ecu"]), "x"),
            "scootie-ecu"
        );
        assert_eq!(prog_name(&argv(&["broker"]), "x"), "broker");
        assert_eq!(prog_name(&[], "fallback"), "fallback");
    }

    #[test]
    fn parser_handles_space_and_equals_values_and_typed_parsing() {
        let args = argv(&[
            "--socket",
            "/tmp/a.sock",
            "--port=8080",
            "--flag",
            "--off=false",
        ]);
        let mut p = Parser::new(&args);
        assert_eq!(p.next_arg(), Ok(Some(Arg::Flag(Cow::Borrowed("--socket")))));
        assert_eq!(p.take_value("--socket").unwrap(), "/tmp/a.sock");
        assert_eq!(p.next_arg(), Ok(Some(Arg::Flag(Cow::Borrowed("--port")))));
        assert_eq!(p.take_parsed::<u16>("--port").unwrap(), 8080);
        assert_eq!(p.next_arg(), Ok(Some(Arg::Flag(Cow::Borrowed("--flag")))));
        assert!(p.take_bool("--flag").unwrap());
        assert_eq!(p.next_arg(), Ok(Some(Arg::Flag(Cow::Borrowed("--off")))));
        assert!(!p.take_bool("--off").unwrap());
        assert_eq!(p.next_arg(), Ok(None));
    }

    #[test]
    fn parser_reports_missing_value_unknown_flag_and_invalid_bool() {
        let args = argv(&["--socket"]);
        let mut p = Parser::new(&args);
        assert!(matches!(p.next_arg(), Ok(Some(Arg::Flag(_)))));
        assert_eq!(
            p.take_value("--socket"),
            Err(ArgError::MissingValue("--socket".into()))
        );

        let args = argv(&["--bogus=1"]);
        let mut p = Parser::new(&args);
        let flag = match p.next_arg().unwrap().unwrap() {
            Arg::Flag(f) => f.into_owned(),
            _ => panic!("expected flag"),
        };
        assert_eq!(
            p.unknown_flag(&flag),
            ArgError::UnknownFlag("--bogus".into())
        );

        let args = argv(&["--debug=maybe"]);
        let mut p = Parser::new(&args);
        assert!(matches!(p.next_arg(), Ok(Some(Arg::Flag(_)))));
        assert!(matches!(
            p.take_bool("--debug"),
            Err(ArgError::InvalidValue { ref flag, ref value, .. }) if flag == "--debug" && value == "maybe"
        ));
    }

    #[test]
    fn parser_handles_double_dash_and_help_anywhere_before_double_dash() {
        let args = argv(&["--socket", "/a", "--help"]);
        let mut p = Parser::new(&args);
        assert!(matches!(p.next_arg(), Ok(Some(Arg::Flag(_)))));
        assert_eq!(p.take_value("--socket").unwrap(), "/a");
        assert_eq!(p.next_arg(), Err(ArgError::Help));

        let args = argv(&["--", "--help", "--socket"]);
        let mut p = Parser::new(&args);
        assert_eq!(p.next_arg(), Ok(Some(Arg::Positional("--help"))));
        assert_eq!(p.next_arg(), Ok(Some(Arg::Positional("--socket"))));
        assert_eq!(p.next_arg(), Ok(None));
    }

    #[test]
    fn parser_single_dash_mode_normalizes_go_style_flags() {
        let args = argv(&["-socket", "/tmp/b", "-verbose=true"]);
        let mut p = Parser::new(&args).allow_single_dash(true);
        assert_eq!(
            p.next_arg(),
            Ok(Some(Arg::Flag(Cow::Owned("--socket".into()))))
        );
        assert_eq!(p.take_value("--socket").unwrap(), "/tmp/b");
        assert_eq!(
            p.next_arg(),
            Ok(Some(Arg::Flag(Cow::Owned("--verbose".into()))))
        );
        assert!(p.take_bool("--verbose").unwrap());
        assert_eq!(p.next_arg(), Ok(None));
    }

    #[test]
    fn parse_socket_only_handles_default_flag_help_and_errors() {
        let default = parse_socket_only(&argv(&["svc"]), "svc", None, "usage: svc");
        assert_eq!(
            default,
            ParseOutcome::Parsed(crate::DEFAULT_SOCKET.to_string())
        );

        let custom = parse_socket_only(
            &argv(&["svc", "--socket=/tmp/custom.sock"]),
            "svc",
            None,
            "usage: svc",
        );
        assert_eq!(custom, ParseOutcome::Parsed("/tmp/custom.sock".to_string()));

        assert_eq!(
            parse_socket_only(&argv(&["svc", "-h"]), "svc", None, "usage: svc"),
            ParseOutcome::Help
        );
        assert!(matches!(
            parse_socket_only(&argv(&["svc", "--bogus"]), "svc", None, "usage: svc"),
            ParseOutcome::Error(msg) if msg.contains("unknown flag") && msg.contains("usage: svc")
        ));
    }
}
