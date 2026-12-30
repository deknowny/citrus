//! A command that prints what it finds in the output files of an agent's background commands.
//!
//! Its own output is one of those files, so without a stage that waits for the end of its input
//! it reads what it has just printed and never stops (30.12: 6.7 GiB of the disk in 40 seconds).

/// Commands that print while they read their files.
const READERS: &[&str] = &[
    "cat", "grep", "egrep", "fgrep", "rg", "cut", "sed", "awk", "gawk", "perl", "strings", "nl",
];
/// Later stages that pass on what they read at once. Any other command may wait or stop.
const FILTERS: &[&str] = &["tr", "uniq", "tee", "fold", "iconv", "rev"];
const WRAPPERS: &[&str] = &[
    "env", "nice", "time", "command", "exec", "nohup", "sudo", "timeout", "gtimeout", "do", "then",
    "else", "!",
];

/// Whether `command` prints files that a pattern takes from the directory its output goes to.
pub(crate) fn unbounded(command: &str) -> bool {
    command.contains("tasks")
        && pipelines(&crate::lanes::without_heredocs(command))
            .iter()
            .any(|stages| {
                let calls: Vec<Vec<&str>> = stages.iter().map(|stage| call(stage)).collect();
                calls.iter().enumerate().any(|(at, words)| {
                    reads_outputs(words) && calls[at + 1..].iter().all(|words| passes_on(words))
                }) && !stages.last().is_some_and(|stage| written_elsewhere(stage))
            })
}

pub(crate) const REFUSAL: &str = "this command prints files that a pattern takes from tasks/, and its own output is one of them: it would read what it prints without end and fill the disk. End the pipeline with `| tail -n 100`, or name one file: tail -c 4000 …/tasks/<id>.output";

/// The stages of every pipeline whose output is the command's own: not a substitution, whose
/// text goes elsewhere, and not a group, which may be limited after its end. Quoted patterns
/// and separators are plain text and become `_`.
fn pipelines(command: &str) -> Vec<Vec<String>> {
    let mut found = Vec::new();
    let mut stages = vec![String::new()];
    let mut open: Vec<char> = Vec::new();
    let mut quote: Option<char> = None;
    let mut previous = ' ';
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        let next = chars.peek().copied().unwrap_or(' ');
        let mut ends = false;
        let mut opens = None;
        let mut closes = false;
        let mut text = None;
        match (quote, c) {
            (Some('"'), '\\') | (None, '\\') => {
                let continues = chars.next() == Some('\n');
                text = Some(if continues { ' ' } else { '_' });
            }
            (Some(end), _) if c == end => quote = None,
            (Some(_), _) => {
                let special = c.is_whitespace() || "*?[|;&<>()".contains(c);
                text = Some(if special { '_' } else { c });
            }
            (None, '\'' | '"') => quote = Some(c),
            (None, '(') => opens = Some('('),
            (None, ')') => closes = true,
            (None, '`') if open.last() == Some(&'`') => closes = true,
            (None, '`') => opens = Some('`'),
            (None, '|') if next == '|' => {
                chars.next();
                ends = true;
            }
            (None, '|') => stages.push(String::new()),
            (None, ';' | '\n') => ends = true,
            (None, '&') if previous != '>' && next != '>' => ends = true,
            (None, _) => text = Some(c),
        }
        if let Some(text) = text
            && let Some(stage) = stages.last_mut()
        {
            stage.push(text);
        }
        if ends || closes || opens.is_some() {
            let ended = std::mem::replace(&mut stages, vec![String::new()]);
            if open.is_empty() {
                found.push(ended);
            }
        }
        if closes {
            open.pop();
        }
        open.extend(opens);
        previous = c;
    }
    if open.is_empty() {
        found.push(stages);
    }
    found
}

/// The command of a stage and its arguments, without assignments and wrappers.
fn call(stage: &str) -> Vec<&str> {
    let mut words = stage.split_whitespace().peekable();
    let mut wrapped = false;
    while let Some(word) = words.peek() {
        let assignment = word.contains('=') && !word.starts_with(['-', '/']);
        let option = wrapped
            && (word.starts_with('-')
                || word
                    .trim_end_matches(['s', 'm', 'h'])
                    .parse::<f64>()
                    .is_ok());
        if !(assignment || option || WRAPPERS.contains(&base(word))) {
            break;
        }
        wrapped = true;
        words.next();
    }
    words.collect()
}

fn base(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn is_grep(name: &str) -> bool {
    matches!(name, "grep" | "egrep" | "fgrep" | "rg")
}

fn reads_outputs(words: &[&str]) -> bool {
    let Some((name, arguments)) = words.split_first() else {
        return false;
    };
    let name = base(name);
    let recursive = name == "rg"
        || arguments.iter().any(|word| {
            *word == "--recursive" || flags(word).is_some_and(|flags| flags.contains(['r', 'R']))
        });
    READERS.contains(&name)
        && !stops(name, arguments)
        && arguments.iter().any(|word| {
            takes_every_output(word)
                || (recursive
                    && is_grep(name)
                    && word.contains("/claude-")
                    && word.trim_end_matches('/').ends_with("/tasks"))
        })
}

/// `…/tasks/*.output` and `…/tasks/b*.output`: any command's output, this one's too. More of
/// the name chooses another command's file.
fn takes_every_output(word: &str) -> bool {
    let Some((directory, name)) = word.rsplit_once('/') else {
        return false;
    };
    let pattern = name.trim_start_matches(|c: char| c.is_ascii_lowercase());
    base(directory) == "tasks"
        && name.len() <= pattern.len() + 1
        && (pattern == "*.output" || (pattern == "*" && word.contains("/claude-")))
}

fn passes_on(words: &[&str]) -> bool {
    let Some((name, arguments)) = words.split_first() else {
        return false;
    };
    let name = base(name);
    (READERS.contains(&name) || FILTERS.contains(&name)) && !stops(name, arguments)
}

/// The letters of a group of short options.
fn flags(word: &str) -> Option<&str> {
    word.strip_prefix('-')
        .filter(|flags| !flags.is_empty() && !flags.starts_with('-'))
}

/// A `grep` that prints names or a count, or stops at a number of matches.
fn stops(name: &str, arguments: &[&str]) -> bool {
    is_grep(name)
        && arguments.iter().any(|word| {
            ["--count", "--quiet", "--files-with", "--max-count"]
                .iter()
                .any(|long| word.starts_with(long))
                || flags(word).is_some_and(|flags| {
                    // The rest of the word after these is their value.
                    flags
                        .chars()
                        .take_while(|c| !"ABCefdDg".contains(*c))
                        .any(|c| "lLcqm".contains(c))
                })
        })
}

fn written_elsewhere(stage: &str) -> bool {
    stage
        .split_whitespace()
        .any(|word| word.contains('>') && !word.starts_with("2>") && word != ">&1")
}

#[cfg(test)]
mod tests {
    use super::unbounded;

    /// Each of these was run on small files with a 10 MB limit and reached it.
    #[test]
    fn a_command_that_prints_its_own_output_is_found() {
        for command in [
            "cat /private/tmp/claude-501/p/s/tasks/*.output 2>/dev/null | grep -a \"ГиБ (\" ; citrus browser status --text | head -3",
            "cat tasks/*.output",
            "sleep 40; cat ../tasks/b*.output 2>/dev/null | grep -E \"^20:5[3-9]|^21:\" ; date",
            "grep -hE \"signed in.*(no later|BAD)\" tasks/*.output | cut -c1-260",
            "grep -HE 'free [0-9.]+ GiB' $D/tasks/*.output | sed \"s#$D/tasks/##\" | cut -c1-200",
            "grep -A40 left \"$D\"/tasks/*.output",
            "cut -c1-200 tasks/*.output",
            "sed -n '/GiB/p' tasks/*.output | tee copy.txt",
            "LC_ALL=C timeout 20 awk '/GiB/' tasks/*.output",
            "date && \\\n  cat tasks/*.output",
            "grep -rh GiB /private/tmp/claude-501/p/s/tasks | cut -c1-200",
        ] {
            assert!(unbounded(command), "{command}");
        }
    }

    #[test]
    fn a_command_that_ends_by_itself_goes_on() {
        for command in [
            "cat tasks/*.output | grep -a GiB | tail -5",
            "grep -h GiB tasks/*.output | sort -u | cut -c1-200",
            "grep -h GiB tasks/*.output 2>/dev/null | head -5",
            "grep -lE GiB tasks/*.output",
            "grep -m1 -h GiB tasks/*.output | cut -c1-200",
            "tail -3 tasks/*.output | cut -c1-200",
            "ls -t tasks/*.output | head -1",
            "F=$(cat tasks/*.output | grep GiB); echo $F",
            "tail -n 14 $(ls -t tasks/*.output | head -1) | cut -c1-200",
            "(cat tasks/*.output | grep GiB) | tail -3",
            "cat tasks/*.output | grep GiB > found.txt",
            "cat tasks/b4et3kn2n.output tasks/b*fugz360v.output | cut -c1-420",
            "echo 'cat tasks/*.output | grep GiB'",
            "cat > note.md <<'E'\ncat tasks/*.output | grep GiB\nE",
            "grep -n 'a|b' crates/userbot/src/tasks/flood/*.rs | cut -c1-170",
            "git grep -n schedule -- crates/userbot/src/tasks/b* | cut -c1-200",
            "grep -rn GiB crates/userbot/src/tasks | cut -c1-200",
        ] {
            assert!(!unbounded(command), "{command}");
        }
    }
}
