//! `citrus fmt`: the layout of a Hrust source file. Indentation follows the
//! brackets (four spaces a level), lines lose trailing spaces, runs of blank
//! lines become one and the file ends with one newline. Words, strings and
//! comments stay as written, so formatting never changes what a file means.

/// The formatted text of a `.ci` file.
#[cfg(test)]
pub fn format(text: &str) -> String {
    format_lines(text, |_, line, open_string| scan(line, open_string), &[])
}

/// Hrust carries raw strings, character literals and block comments. Read
/// brackets from the Hrust lexer so punctuation inside those cannot indent code.
pub fn format_hrust(text: &str) -> Result<String, String> {
    use hrust::syntax::{Tok, lex};

    let tokens = lex(text).map_err(|error| error.render("Hrust source"))?;
    let lines: Vec<_> = text.split_inclusive('\n').collect();
    let mut offsets = Vec::with_capacity(lines.len());
    let mut offset = 0;
    for line in &lines {
        offsets.push(offset);
        offset += line.len();
    }
    let mut scans: Vec<_> = lines.iter().map(|_| Scan::default()).collect();
    let mut started = vec![false; scans.len()];
    let mut preserve = vec![false; scans.len()];
    for token in &tokens {
        let line = (token.pos.line - 1) as usize;
        if matches!(token.tok, Tok::Eof) {
            break;
        }
        if matches!(token.tok, Tok::Str(_) | Tok::Punct("&")) {
            let column = (token.pos.col - 1) as usize;
            let byte = lines[line].char_indices().nth(column).map(|(byte, _)| byte);
            if let Some(byte) = byte {
                let source = &text[offsets[line] + byte..];
                preserve[line + 1..line + 1 + string_line_breaks(source)].fill(true);
            }
        }
        let scan = &mut scans[line];
        match token.tok {
            Tok::Punct("{" | "[" | "(") => {
                scan.brackets.push(true);
                started[line] = true;
            }
            Tok::Punct("}" | "]" | ")") => {
                scan.brackets.push(false);
                if !started[line] {
                    scan.leading_closers += 1;
                }
            }
            _ => started[line] = true,
        }
    }

    let formatted = format_lines(
        text,
        |index, _, _| std::mem::take(&mut scans[index]),
        &preserve,
    );
    let after = lex(&formatted).map_err(|error| error.render("formatted Hrust source"))?;
    if tokens
        .iter()
        .map(|token| &token.tok)
        .ne(after.iter().map(|token| &token.tok))
    {
        return Err("formatting would change a Hrust token".into());
    }
    Ok(formatted)
}

fn string_line_breaks(source: &str) -> usize {
    if let Some(raw) = source.strip_prefix('r') {
        let hashes = raw.bytes().take_while(|byte| *byte == b'#').count();
        if let Some(content) = raw[hashes..].strip_prefix('"') {
            let closing = format!("\"{}", "#".repeat(hashes));
            return content
                .split_once(&closing)
                .map_or(0, |(value, _)| value.matches('\n').count());
        }
    }
    let Some(content) = source
        .strip_prefix('"')
        .or_else(|| source.strip_prefix("b\""))
    else {
        return 0;
    };
    let mut chars = content.chars();
    let mut breaks = 0;
    while let Some(ch) = chars.next() {
        match ch {
            '"' => break,
            '\\' => breaks += usize::from(chars.next() == Some('\n')),
            '\n' => breaks += 1,
            _ => {}
        }
    }
    breaks
}

fn format_lines(
    text: &str,
    mut scan_line: impl FnMut(usize, &str, bool) -> Scan,
    preserve: &[bool],
) -> String {
    let mut out: Vec<String> = Vec::new();
    // Open brackets by the line that opened them: a line opening several
    // (`#[paths(`) indents what follows by one level, not by each.
    let mut levels: Vec<usize> = Vec::new();
    // Inside a string that continues on the next line: copy lines as they are.
    let mut open_string = false;
    for (index, raw) in text.lines().enumerate() {
        if preserve.get(index) == Some(&true) {
            let scan = scan_line(index, raw, false);
            apply(&mut levels, &scan);
            out.push(raw.to_owned());
            continue;
        }
        if open_string {
            let scan = scan_line(index, raw, true);
            open_string = scan.open_string;
            apply(&mut levels, &scan);
            out.push(raw.trim_end().to_owned());
            continue;
        }
        let line = raw.trim();
        if line.is_empty() {
            if out.last().is_some_and(|last| !last.is_empty()) {
                out.push(String::new());
            }
            continue;
        }
        let scan = scan_line(index, line, false);
        // Levels the line's leading closers end.
        let mut ended = 0;
        let mut closers = scan.leading_closers;
        for open in levels.iter().rev() {
            if closers >= *open {
                closers -= open;
                ended += 1;
            } else {
                // `] - [` closes part of a level: it lines up with its opener.
                if closers > 0 {
                    ended += 1;
                }
                break;
            }
        }
        let mut level = levels.len() - ended;
        // A continued expression (`.context(…)`, `&& …`) sits one level in.
        if [".", "&&", "||", "?"]
            .iter()
            .any(|start| line.starts_with(start))
        {
            level += 1;
        }
        out.push(format!("{}{}", "    ".repeat(level), line));
        open_string = scan.open_string;
        apply(&mut levels, &scan);
    }
    while out.first().is_some_and(String::is_empty) {
        out.remove(0);
    }
    while out.last().is_some_and(String::is_empty) {
        out.pop();
    }
    let mut text = out.join("\n");
    text.push('\n');
    text
}

#[derive(Default)]
struct Scan {
    /// Closing brackets before anything else on the line.
    leading_closers: usize,
    /// Brackets in order: `true` opens, `false` closes.
    brackets: Vec<bool>,
    open_string: bool,
}

/// Closers pop from the newest level; what the line still has open is one level.
/// A line that closed part of the newest level and opens again (`] - [`)
/// continues that level.
fn apply(levels: &mut Vec<usize>, scan: &Scan) {
    let mut opened = 0;
    let mut reopens = false;
    for &open in &scan.brackets {
        if open {
            opened += 1;
        } else if opened > 0 {
            opened -= 1;
        } else if let Some(last) = levels.last_mut() {
            *last -= 1;
            reopens = *last > 0;
            if *last == 0 {
                levels.pop();
            }
        }
    }
    if opened > 0 {
        match levels.last_mut() {
            Some(last) if reopens => *last += opened,
            _ => levels.push(opened),
        }
    }
}

/// Brackets of one line outside strings and comments.
#[cfg(test)]
fn scan(line: &str, in_string: bool) -> Scan {
    let mut scan = Scan {
        leading_closers: 0,
        brackets: Vec::new(),
        open_string: in_string,
    };
    let mut leading = !in_string;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if scan.open_string {
            match c {
                '\\' => {
                    chars.next();
                }
                '"' => scan.open_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                scan.open_string = true;
                leading = false;
            }
            '/' if chars.peek() == Some(&'/') => break,
            '{' | '[' | '(' => {
                scan.brackets.push(true);
                leading = false;
            }
            '}' | ']' | ')' => {
                scan.brackets.push(false);
                if leading {
                    scan.leading_closers += 1;
                }
            }
            c if c.is_whitespace() => {}
            _ => leading = false,
        }
    }
    scan
}

#[cfg(test)]
mod tests {
    use super::{format, format_hrust};

    #[test]
    fn indentation_follows_brackets_and_keeps_words() {
        let text = "#![citrus(2)]\n\n\n/// A group.\n#[paths(\n\"a/**\", // {not a bracket\n  \"b/**\",\n)]\ngroup g {\n      check c {\n  run!(\"echo '{x}' }\")?;   \n}\n}\n\n";
        assert_eq!(
            format(text),
            "#![citrus(2)]\n\n/// A group.\n#[paths(\n    \"a/**\", // {not a bracket\n    \"b/**\",\n)]\ngroup g {\n    check c {\n        run!(\"echo '{x}' }\")?;\n    }\n}\n"
        );
    }

    #[test]
    fn a_line_closing_part_of_a_level_lines_up_with_its_opener() {
        let text = "#[paths([\n\"a\",\n] - [\n\"b\",\n])]\ngroup g {}\n";
        assert_eq!(
            format(text),
            "#[paths([\n    \"a\",\n] - [\n    \"b\",\n])]\ngroup g {}\n"
        );
    }

    #[test]
    fn formatting_twice_changes_nothing() {
        let once = format("group g {\ncheck c { run!(\"x\")?; }\n  }\n");
        assert_eq!(format(&once), once);
    }

    #[test]
    fn hrust_configuration_and_its_body_keep_literal_contents() {
        let fixture = include_str!("../../tests/fixtures/hrust/format.hrs");
        let layout = format_hrust(fixture).unwrap();
        assert_ne!(layout, fixture);
        assert!(layout.contains("    let raw ="));
        assert!(layout.contains("\n  raw content\n"));
        assert!(layout.contains("\n  byte content\n"));
        assert!(layout.contains("    let ch = '}'"));
        assert_eq!(format_hrust(&layout).unwrap(), layout);
    }
}
