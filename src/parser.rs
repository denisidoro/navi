use crate::common::fs;
use crate::deser;
use crate::finder::structures::{Opts as FinderOpts, SuggestionType};
use crate::prelude::*;
use crate::structures::cheat::VariableMap;
use crate::structures::item::Item;
use std::io::Write;

lazy_static! {
    pub static ref VAR_LINE_REGEX: Regex = Regex::new(r"^\$\s*([^:]+):(.*)").expect("Invalid regex");
}

fn require_flag_value<I>(flag: &str, iter: &mut std::iter::Peekable<I>) -> Result<String>
where
    I: Iterator<Item = String>,
{
    iter.next()
        .ok_or_else(|| anyhow!("No value provided for the flag `{}`", flag))
}

fn parse_opts(text: &str) -> Result<FinderOpts> {
    parse_opts_inner(text).context("Failed to parse finder options")
}

fn parse_opts_inner(text: &str) -> Result<FinderOpts> {
    let mut multi = false;
    let mut prevent_extra = false;

    let mut opts = FinderOpts::var_default();

    let parts = shellwords::split(text).map_err(|_| anyhow!("Given options are missing a closing quote"))?;

    // Boolean navi flags are not fzf options and are handled on their own.
    // `--expand` is applied before `--map`, so an explicit `--map` still wins.
    let mut remaining = Vec::new();
    for part in parts {
        match part.as_str() {
            "--multi" => multi = true,
            "--prevent-extra" => prevent_extra = true,
            "--expand" => opts.map = Some(format!("{} fn map::expand", fs::exe_string())),
            _ => remaining.push(part),
        }
    }

    // Flags the finder accepts without a value (`--no-sort`, `--tac`, ...).
    // Pairing every token with the next one treated these as missing values and
    // aborted the rest of the cheatsheet (#847).
    let mut passthrough = Vec::new();
    let mut iter = remaining.into_iter().peekable();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--headers" | "--header-lines" => {
                let value = require_flag_value(&flag, &mut iter)?;
                opts.header_lines = value
                    .parse::<u8>()
                    .context("Value for `--headers` is invalid u8")?;
            }
            "--column" => {
                let value = require_flag_value(&flag, &mut iter)?;
                opts.column = Some(
                    value
                        .parse::<u8>()
                        .context("Value for `--column` is invalid u8")?,
                );
            }
            "--map" => opts.map = Some(require_flag_value(&flag, &mut iter)?),
            "--delimiter" => opts.delimiter = Some(require_flag_value(&flag, &mut iter)?),
            "--query" => opts.query = Some(require_flag_value(&flag, &mut iter)?),
            "--filter" => opts.filter = Some(require_flag_value(&flag, &mut iter)?),
            "--preview" => opts.preview = Some(require_flag_value(&flag, &mut iter)?),
            "--preview-window" => opts.preview_window = Some(require_flag_value(&flag, &mut iter)?),
            "--header" => opts.header = Some(require_flag_value(&flag, &mut iter)?),
            "--fzf-overrides" => opts.overrides = Some(require_flag_value(&flag, &mut iter)?),
            other if other.starts_with('-') => {
                // Unknown option followed by a non-flag token: keep ignoring both.
                // A lone flag is a valueless finder option and must be forwarded.
                if iter.peek().is_some_and(|next| !next.starts_with('-')) {
                    iter.next();
                } else {
                    passthrough.push(flag);
                }
            }
            other => return Err(anyhow!("No value provided for the flag `{}`", other)),
        }
    }

    if !passthrough.is_empty() {
        let extra = passthrough.join(" ");
        opts.overrides = Some(match opts.overrides.take() {
            Some(existing) if !existing.trim().is_empty() => format!("{existing} {extra}"),
            _ => extra,
        });
    }

    let suggestion_type = match (multi, prevent_extra) {
        (true, _) => SuggestionType::MultipleSelections, // multi wins over prevent-extra
        (false, false) => SuggestionType::SingleRecommendation,
        (false, true) => SuggestionType::SingleSelection,
    };
    opts.suggestion_type = suggestion_type;

    Ok(opts)
}

fn parse_variable_line(line: &str) -> Result<(&str, &str, Option<FinderOpts>)> {
    let caps = VAR_LINE_REGEX
        .captures(line)
        .ok_or_else(|| anyhow!("No variables, command, and options found in the line `{}`", line))?;
    let variable = caps
        .get(1)
        .ok_or_else(|| anyhow!("No variable captured in the line `{}`", line))?
        .as_str()
        .trim();
    let mut command_plus_opts = caps
        .get(2)
        .ok_or_else(|| anyhow!("No command and options captured in the line `{}`", line))?
        .as_str()
        .split("---");
    let command = command_plus_opts
        .next()
        .ok_or_else(|| anyhow!("No command captured in the line `{}`", line))?;
    let command_options = command_plus_opts.next().map(parse_opts).transpose()?;
    Ok((variable, command, command_options))
}

fn without_prefix(line: &str) -> String {
    // The prefix character (#, %, @) is always 1-byte ASCII.
    // Skip it and let trim() handle any whitespace separator, including
    // multi-byte whitespace like non-breaking space (\u{a0}).
    line.get(1..).unwrap_or("").trim().to_string()
}

#[derive(Clone, Default)]
pub struct FilterOpts {
    pub allowlist: Vec<String>,
    pub denylist: Vec<String>,
    pub hash: Option<u64>,
}

pub struct Parser<'a> {
    pub variables: VariableMap,
    visited_lines: HashSet<u64>,
    filter: FilterOpts,
    writer: &'a mut dyn Write,
    write_fn: fn(&Item) -> String,
}

fn without_first(string: &str) -> String {
    let mut chars = string.chars();
    chars.next();
    chars.as_str().to_string()
}

fn gen_lists(tag_rules: &str) -> FilterOpts {
    let words: Vec<_> = tag_rules.split(',').collect();

    let allowlist = words
        .iter()
        .filter(|w| !w.starts_with('!'))
        .map(|w| w.to_string())
        .collect();

    let denylist = words
        .iter()
        .filter(|w| w.starts_with('!'))
        .map(|w| without_first(w))
        .collect();

    FilterOpts {
        allowlist,
        denylist,
        ..Default::default()
    }
}

impl<'a> Parser<'a> {
    pub fn new(writer: &'a mut dyn Write, is_terminal: bool) -> Self {
        let write_fn = if is_terminal {
            deser::terminal::write
        } else {
            deser::raycast::write
        };

        let filter = match CONFIG.tag_rules() {
            Some(tr) => gen_lists(&tr),
            None => Default::default(),
        };

        Self {
            variables: Default::default(),
            visited_lines: Default::default(),
            filter,
            write_fn,
            writer,
        }
    }

    pub fn set_hash(&mut self, hash: u64) {
        self.filter.hash = Some(hash)
    }

    fn write_cmd(&mut self, item: &Item) -> Result<()> {
        if item.comment.is_empty() || item.snippet.trim().is_empty() {
            return Ok(());
        }

        let hash = item.hash();
        if self.visited_lines.contains(&hash) {
            return Ok(());
        }
        self.visited_lines.insert(hash);

        if !self.filter.denylist.is_empty() {
            for v in &self.filter.denylist {
                if item.tags.contains(v) {
                    return Ok(());
                }
            }
        }

        if !self.filter.allowlist.is_empty() {
            let mut should_allow = false;
            for v in &self.filter.allowlist {
                if item.tags.contains(v) {
                    should_allow = true;
                    break;
                }
            }
            if !should_allow {
                return Ok(());
            }
        }

        if let Some(h) = self.filter.hash {
            if h != hash {
                return Ok(());
            }
        }

        let write_fn = self.write_fn;

        self.writer
            .write_all(write_fn(item).as_bytes())
            .context("Failed to write command to finder's stdin")
    }

    pub fn read_lines(
        &mut self,
        lines: impl Iterator<Item = Result<String>>,
        id: &str,
        file_index: Option<usize>,
    ) -> Result<()> {
        let mut item = Item::new(file_index);

        let mut should_break = false;

        let mut variable_cmd = String::from("");

        let mut inside_snippet: bool = false;

        for (line_nr, line_result) in lines.enumerate() {
            let line = line_result
                .with_context(|| format!("Failed to read line number {line_nr} in cheatsheet `{id}`"))?;

            if should_break {
                break;
            }

            // duplicate
            // if !item.tags.is_empty() && !item.comment.is_empty() {}

            // blank
            if line.is_empty() {
                if !item.snippet.is_empty() {
                    item.snippet.push_str(deser::LINE_SEPARATOR);
                }
            }
            // tag
            else if line.starts_with('%') {
                should_break = self.write_cmd(&item).is_err();
                item.snippet = String::from("");
                item.tags = without_prefix(&line);
            }
            // dependency
            else if line.starts_with('@') {
                let tags_dependency = without_prefix(&line);
                self.variables.insert_dependency(&item.tags, &tags_dependency);
            }
            // raycast icon
            else if let Some(icon) = line.strip_prefix("; raycast.icon:") {
                item.icon = Some(icon.trim().into());
            }
            // metacomment
            else if line.starts_with(';') {
            }
            // comment
            else if line.starts_with('#') {
                should_break = self.write_cmd(&item).is_err();
                item.snippet = String::from("");
                item.comment = without_prefix(&line);
            }
            // variable
            else if !variable_cmd.is_empty()
                || (line.starts_with('$') && line.contains(':')) && !inside_snippet
            {
                should_break = self.write_cmd(&item).is_err();

                item.snippet = String::from("");

                variable_cmd.push_str(line.trim_end_matches('\\'));

                if !line.ends_with('\\') {
                    let full_variable_cmd = variable_cmd.clone();
                    let (variable, command, opts) =
                        parse_variable_line(&full_variable_cmd).with_context(|| {
                            format!(
                                "Failed to parse variable line. See line number {} in cheatsheet `{}`",
                                line_nr + 1,
                                id
                            )
                        })?;
                    variable_cmd = String::from("");
                    self.variables
                        .insert_suggestion(&item.tags, variable, (String::from(command), opts));
                }
            }
            // markdown snippet
            else if line.starts_with("```") {
                inside_snippet = !inside_snippet;
            }
            // snippet
            else {
                if !item.snippet.is_empty() {
                    item.snippet.push_str(deser::LINE_SEPARATOR);
                }
                item.snippet.push_str(&line);
            }
        }

        if !should_break {
            let _ = self.write_cmd(&item);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_without_prefix_multibyte() {
        // Non-breaking space (\u{a0}) after '#' is 2 bytes in UTF-8.
        // Byte-indexing with [2..] would panic on this input.
        let line = "#\u{a0}do not fragment off";
        assert_eq!(without_prefix(line), "do not fragment off");
    }

    #[test]
    fn test_without_prefix_ascii() {
        assert_eq!(without_prefix("# hello"), "hello");
        assert_eq!(without_prefix("% tags"), "tags");
        assert_eq!(without_prefix("@ dep"), "dep");
        // No space after prefix: skip only the prefix char
        assert_eq!(without_prefix("#comment"), "comment");
    }

    #[test]
    fn test_without_prefix_short() {
        assert_eq!(without_prefix("#"), "");
        assert_eq!(without_prefix("# "), "");
        assert_eq!(without_prefix(""), "");
        // Old panic case: len() is 3 (> 2) but byte 2 is inside a multibyte char
        assert_eq!(without_prefix("#\u{a0}"), "");
    }

    #[test]
    fn test_parse_variable_line() {
        let (variable, command, command_options) =
            parse_variable_line("$ user : echo -e \"$(whoami)\\nroot\" --- --prevent-extra").unwrap();
        assert_eq!(command, " echo -e \"$(whoami)\\nroot\" ");
        assert_eq!(variable, "user");
        let opts = command_options.unwrap();
        assert_eq!(opts.header_lines, 0);
        assert_eq!(opts.column, None);
        assert_eq!(opts.delimiter, None);
        assert_eq!(opts.suggestion_type, SuggestionType::SingleSelection);
    }

    #[test]
    fn parses_variable_query() {
        let (_, _, command_options) = parse_variable_line("$ title: echo titles --- --query test").unwrap();

        assert_eq!(command_options.unwrap().query.as_deref(), Some("test"));
    }

    fn overrides_include(opts: &FinderOpts, flag: &str) -> bool {
        opts.overrides
            .as_deref()
            .unwrap_or("")
            .split_whitespace()
            .any(|part| part == flag)
    }

    /// A valueless finder flag such as `--no-sort` must not abort parsing.
    /// Otherwise every cheat that follows that variable line disappears (#847).
    #[test]
    fn valueless_fzf_flag_keeps_following_snippet() {
        let cheat = "\
% test
$ a: echo \"123\" --- --no-sort
# test
echo <a>
";
        let mut output = Vec::new();
        let (command, overrides) = {
            let mut parser = Parser::new(&mut output, false);
            parser
                .read_lines(
                    cheat.lines().map(|line| Ok(line.to_string())),
                    "test.cheat",
                    Some(0),
                )
                .unwrap();

            let (command, opts) = parser
                .variables
                .get_suggestion("test", "a")
                .expect("variable suggestion")
                .clone();
            let opts = opts.expect("finder opts");
            (command, opts.overrides)
        };

        let text = String::from_utf8(output).unwrap();
        assert!(
            text.contains("echo <a>"),
            "snippet after a --no-sort variable was dropped: {text:?}"
        );
        assert_eq!(command.trim(), "echo \"123\"");
        assert!(
            overrides
                .as_deref()
                .unwrap_or("")
                .split_whitespace()
                .any(|part| part == "--no-sort"),
            "expected --no-sort to be forwarded, got {overrides:?}"
        );
    }

    #[test]
    fn valueless_fzf_flag_does_not_swallow_next_option() {
        let (_, _, command_options) =
            parse_variable_line("$ a: echo 123 --- --no-sort --header pick").unwrap();
        let opts = command_options.unwrap();
        assert_eq!(opts.header.as_deref(), Some("pick"));
        assert!(
            overrides_include(&opts, "--no-sort"),
            "expected --no-sort to be forwarded, got {:?}",
            opts.overrides
        );
    }

    #[test]
    fn valueless_flag_is_kept_alongside_fzf_overrides() {
        let (_, _, command_options) =
            parse_variable_line("$ a: echo 123 --- --fzf-overrides '--tac' --no-sort").unwrap();
        let opts = command_options.unwrap();
        assert!(overrides_include(&opts, "--tac"), "{:?}", opts.overrides);
        assert!(overrides_include(&opts, "--no-sort"), "{:?}", opts.overrides);
    }

    #[test]
    fn value_flag_still_requires_a_value() {
        let err = parse_variable_line("$ a: echo 123 --- --header").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("No value provided for the flag `--header`"), "{msg}");
    }

    #[test]
    fn unknown_option_with_value_is_still_ignored() {
        let (_, _, command_options) =
            parse_variable_line("$ a: echo 123 --- --not-a-real-option something --query q").unwrap();
        let opts = command_options.unwrap();
        assert_eq!(opts.query.as_deref(), Some("q"));
        assert!(
            !overrides_include(&opts, "--not-a-real-option"),
            "{:?}",
            opts.overrides
        );
        assert!(!overrides_include(&opts, "something"), "{:?}", opts.overrides);
    }
}
