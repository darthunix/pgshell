//! `pgshell run` without a command: a prompt whose commands all go through one psql.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fmt::Display;
use std::fs::{self, File};
use std::io::{self, BufRead, IsTerminal, Write};
use std::num::NonZeroU32;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustyline::completion::{Completer, FilenameCompleter, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::DefaultHistory;
use rustyline::validate::Validator;
use rustyline::{CompletionType, Config, Context, Editor, Helper};

use crate::commands::{at, decode_chunk, function, quote, send};
use crate::psql::{self, Session};

/// Runs each line of stdin as a command on the server. The server starts a new shell for
/// every command, so the directory, the variables and `$?` are carried over by us.
pub fn shell(chunk: NonZeroU32) -> io::Result<()> {
    let mut shell = Shell {
        session: Session::open()?,
        chunk,
        state: State {
            // The server's own directory is a bad place to start: it holds the database.
            dir: b"/".to_vec(),
            status: b"0".to_vec(),
            vars: b"/dev/null".to_vec(),
        },
    };
    let file = shell.execute(b"mktemp 2>/dev/null; cd 2>/dev/null", None)?;
    shell.state.vars = file.trim_ascii().to_vec();
    if shell.state.vars.is_empty() {
        return Err(io::Error::other("cannot start a shell on the server"));
    }
    let shell = RefCell::new(shell);
    let result = if io::stdin().is_terminal() {
        prompt(&shell)
    } else {
        script_lines(&shell)
    };
    let mut shell = shell.into_inner();
    let remove = [b"rm -f ".to_vec(), quote(&shell.state.vars)].concat();
    shell.state.vars = b"/dev/null".to_vec();
    result.and_then(|()| shell.execute(&remove, None).map(|_| ()))
}

fn script_lines(shell: &RefCell<Shell>) -> io::Result<()> {
    let (mut stdin, mut line) = (io::stdin().lock(), Vec::new());
    while stdin.read_until(b'\n', &mut line)? > 0 {
        if !shell.borrow_mut().line(line.trim_ascii())? {
            break;
        }
        line.clear();
    }
    Ok(())
}

fn prompt(shell: &RefCell<Shell>) -> io::Result<()> {
    let config = Config::builder()
        .completion_type(CompletionType::List)
        .auto_add_history(true)
        .build();
    let mut editor = Editor::<_, DefaultHistory>::with_config(config).map_err(io::Error::other)?;
    editor.set_helper(Some(Complete(shell)));
    loop {
        let dir = String::from_utf8_lossy(&shell.borrow().state.dir).into_owned();
        match editor.readline(&format!("{dir}$ ")) {
            Ok(line) => {
                if !shell.borrow_mut().line(line.trim().as_bytes())? {
                    return Ok(());
                }
            }
            Err(ReadlineError::Interrupted) => {}
            Err(ReadlineError::Eof) => return Ok(()),
            Err(e) => return Err(io::Error::other(e)),
        }
    }
}

struct Shell {
    session: Session,
    chunk: NonZeroU32,
    state: State,
}

/// What the next command takes over from the previous one.
#[derive(Clone)]
struct State {
    dir: Vec<u8>,
    status: Vec<u8>,
    /// The server file with the variables. They stay there, as queries get into the log.
    vars: Vec<u8>,
}

impl Shell {
    /// Runs a line of input and prints the output; returns false if it ends the session.
    fn line(&mut self, line: &[u8]) -> io::Result<bool> {
        let name = line.split(u8::is_ascii_whitespace).next();
        match name.unwrap_or_default() {
            b"" => {}
            b"exit" => return Ok(false),
            b"edit" => self.edit(&line[4..])?,
            b"upload" => self.upload(line)?,
            b"download" => self.download(line)?,
            _ => {
                let output = self.execute(line, None)?;
                self.print(&output)?;
            }
        }
        Ok(true)
    }

    fn print(&self, output: &[u8]) -> io::Result<()> {
        let mut out = io::stdout();
        out.write_all(output)?;
        // The prompt must begin on a line of its own.
        if io::stdin().is_terminal() && output.last().is_some_and(|&b| b != b'\n') {
            out.write_all(b"\n")?;
        }
        out.flush()
    }

    /// Reports a local error, which does not end the session.
    fn fail(&mut self, message: impl Display) -> io::Result<()> {
        self.state.status = b"1".to_vec();
        eprintln!("pgshell: {message}");
        Ok(())
    }

    /// `upload LOCAL REMOTE`: each path is parsed by the shell of its side, and may be a
    /// directory. Here and in `download` the file is held in memory.
    fn upload(&mut self, line: &[u8]) -> io::Result<()> {
        let [_, local, remote] = words(line)[..] else {
            return self.fail("usage: upload LOCAL REMOTE");
        };
        let local = match local_path(local) {
            Ok(path) => path,
            Err(e) => return self.fail(e),
        };
        let data = match fs::read(&local) {
            Ok(data) => data,
            Err(e) => return self.fail(at(&local, e)),
        };
        let name = local.file_name().unwrap_or_default();
        let save = [
            &one_argument(remote, "upload LOCAL REMOTE")[..],
            b"[ ! -d \"$1\" ] || set -- \"${1%/}\"/",
            &quote(name.as_bytes()),
            b"; cat > \"$1\"",
        ]
        .concat();
        // Stays so if the server does not tell the status.
        self.state.status = b"1".to_vec();
        let output = self.execute(&save, Some(&data))?;
        self.print(&output)
    }

    /// `download REMOTE LOCAL`: does not overwrite a local file.
    fn download(&mut self, line: &[u8]) -> io::Result<()> {
        let [_, remote, local] = words(line)[..] else {
            return self.fail("usage: download REMOTE LOCAL");
        };
        let mut local = match local_path(local) {
            Ok(path) => path,
            Err(e) => return self.fail(e),
        };
        if local.symlink_metadata().is_ok() && !local.is_dir() {
            return self.fail(format!("{} already exists", local.display()));
        }
        // The name and the content.
        let load = [
            &one_argument(remote, "download REMOTE LOCAL")[..],
            b"[ ! -d \"$1\" ] || { echo \"$1: is a directory\"; exit 1; }; \
              : < \"$1\" || exit; printf '%s\\0' \"$1\"; cat < \"$1\"",
        ]
        .concat();
        self.state.status = b"1".to_vec();
        let output = self.execute(&load, None)?;
        if self.state.status != b"0" {
            return self.print(&output);
        }
        let mut parts = output.splitn(2, |&b| b == 0);
        let name = Path::new(OsStr::from_bytes(parts.next().unwrap_or_default()));
        let data = parts.next().unwrap_or_default();
        if local.is_dir() {
            local.push(name.file_name().unwrap_or_default());
        }
        let mut file = match File::create_new(&local) {
            Ok(file) => file,
            Err(e) => return self.fail(at(&local, e)),
        };
        if let Err(e) = file.write_all(data) {
            let _ = fs::remove_file(&local);
            return self.fail(at(&local, e));
        }
        Ok(())
    }

    /// Opens a server file in the local editor and writes it back if it was changed.
    /// `args` are parsed by the server, so quotes, `~` and variables work.
    fn edit(&mut self, args: &[u8]) -> io::Result<()> {
        // The checksum, whether it can be written, the name and the content; no checksum if
        // there is no such file.
        let load = [
            &one_argument(args, "edit FILE")[..],
            b"if [ -f \"$1\" ]; then cksum < \"$1\" || exit; \
              elif [ -e \"$1\" ]; then echo \"$1: not a regular file\"; exit 1; \
              else echo; fi; \
              if [ -e \"$1\" ]; then [ -w \"$1\" ]; else [ -w \"$(dirname -- \"$1\")\" ]; fi \
              && echo w || echo r; \
              printf '%s\\n' \"$1\"; [ ! -f \"$1\" ] || cat < \"$1\"",
        ]
        .concat();
        // Stays so if the server does not tell the status.
        self.state.status = b"1".to_vec();
        let output = self.execute(&load, None)?;
        if self.state.status != b"0" {
            return self.print(&output);
        }
        let mut parts = output.splitn(4, |&b| b == b'\n');
        let mut part = || parts.next().unwrap_or_default();
        let (sum, access, name, content) = (part(), part(), part(), part());

        let dir = std::env::temp_dir().join(format!("pgshell-{}", psql::unique_id()));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        // The name lets the editor recognize the type of the file.
        let local = dir.join(
            Path::new(OsStr::from_bytes(name))
                .file_name()
                .unwrap_or("file".as_ref()),
        );
        fs::write(&local, content)?;
        if access != b"w" {
            eprintln!("pgshell: no write permission on the server, changes will not be saved");
            // Editors show it too: a full-screen one hides the message above.
            fs::set_permissions(&local, fs::Permissions::from_mode(0o400))?;
        }
        let editor = ["VISUAL", "EDITOR"].iter().find_map(std::env::var_os);
        let mut command = editor.unwrap_or_else(|| "vi".into());
        command.push(" \"$1\"");
        let status = Command::new("sh")
            .arg("-c")
            .arg(command)
            .arg("sh")
            .arg(&local)
            .status()?;
        let edited = fs::read(&local)?;
        if edited == content {
            eprintln!("pgshell: no changes");
            return fs::remove_dir_all(&dir);
        }
        let kept = format!("not saved, your version is in {}", local.display());
        self.state.status = b"1".to_vec();
        if !status.success() {
            eprintln!("pgshell: the editor failed ({status}), {kept}");
            return Ok(());
        }
        let name = quote(name);
        let save = [
            b"[ \"$(cksum 2>/dev/null < ",
            &name[..],
            b")\" = ",
            &quote(sum),
            b" ] || { echo 'the file has changed on the server'; exit 1; }; cat > ",
            &name,
        ]
        .concat();
        let output = self
            .execute(&save, Some(&edited))
            .inspect_err(|_| eprintln!("pgshell: {kept}"))?;
        self.print(&output)?;
        if self.state.status != b"0" {
            eprintln!("pgshell: {kept}");
            return Ok(());
        }
        fs::remove_dir_all(&dir)
    }

    /// Runs one command, with `input` as its stdin, and returns its output. An error means
    /// that the session is over; an error of the server is only printed.
    fn execute(&mut self, command: &[u8], input: Option<&[u8]>) -> io::Result<Vec<u8>> {
        let id = psql::unique_id();
        let mark = format!("pgshell-state-{id}");
        let script = script(&self.state, command, &mark);
        let take = |n: u64| {
            format!(
                "delete from pgshell_buffer where id = '{id}' and n = {n} \
                 returning replace(encode(data, 'base64'), chr(10), ''), length(data); "
            )
        };
        let mut sql = function(
            "pgshell_run",
            &id,
            OsStr::from_bytes(&script),
            &format!(", {}", self.chunk),
        );
        // One line: some wrappers wait for a prompt after each.
        sql.pop();
        sql.extend(take(0).as_bytes());
        if let Some(input) = input {
            // All or nothing: the command must not run with a part of its input.
            let mut all = b"begin;\n".to_vec();
            send(&mut all, &id, input, Path::new("input"), self.chunk)?;
            all.extend(&sql);
            all.extend(b"commit;");
            sql = all;
        }

        // shortcut: the output is held in memory to find the state at its end; stream it if
        // somebody prints gigabytes into a terminal.
        let (mut count, mut received, mut output) = (0, 0, Vec::new());
        let mut on_line = |line: &[u8]| {
            let line = line.trim_ascii();
            let mut data = Vec::new();
            if let Some(n) = std::str::from_utf8(line).ok().and_then(|s| s.parse().ok()) {
                count = n;
            } else if decode_chunk(&mut data, line).is_ok() {
                received += 1;
                output.extend(data);
            } else if !line.is_empty() {
                // An error of the server, which some wrappers put into the output.
                eprintln!("{}", String::from_utf8_lossy(line));
            }
            count
        };
        let count: u64 = self.session.ask(&sql, &mut on_line)?;
        // In parts, so that neither side blocks on a full pipe.
        for first in (1..count).step_by(100) {
            let sql: String = (first..count.min(first + 100)).map(take).collect();
            self.session.ask(sql.as_bytes(), &mut on_line)?;
        }
        let end = output
            .windows(mark.len())
            .rposition(|w| w == mark.as_bytes());
        // No state if the command was killed or replaced the shell: keep the old one.
        if let Some(end) = end {
            let tail = &output[end + mark.len() + 1..];
            let mut parts = tail
                .strip_suffix(b"\n")
                .unwrap_or(tail)
                .splitn(2, |&b| b == b'\n');
            let mut part = || parts.next().unwrap_or_default().to_vec();
            (self.state.status, self.state.dir) = (part(), part());
            output.truncate(end);
        }
        if received != count {
            eprintln!("pgshell: received {received} of {count} chunks");
            self.state.status = b"1".to_vec();
        }
        Ok(output)
    }
}

/// The start of a command that puts its only argument, parsed by the server, into `$1`.
fn one_argument(args: &[u8], usage: &str) -> Vec<u8> {
    let mut script = b"eval ".to_vec();
    script.extend(quote(&[b"set -- ", args].concat()));
    script
        .extend(format!(" || exit; [ $# = 1 ] || {{ echo 'usage: {usage}'; exit 2; }}; ").bytes());
    script
}

/// The path in `word`, which the local shell parses.
fn local_path(word: &[u8]) -> io::Result<PathBuf> {
    let script = [b"set -- ", word, b"\n[ $# = 1 ] && printf %s \"$1\""].concat();
    let output = Command::new("sh")
        .arg("-c")
        .arg(OsStr::from_bytes(&script))
        .stderr(Stdio::inherit())
        .output()?;
    if !output.status.success() {
        let word = String::from_utf8_lossy(word);
        return Err(io::Error::other(format!("not a single local path: {word}")));
    }
    Ok(OsString::from_vec(output.stdout).into())
}

/// The words of `line` as they are written, with quotes and backslashes.
fn words(line: &[u8]) -> Vec<&[u8]> {
    let (mut quote, mut escaped) = (None, false);
    line.split(|&b| {
        if escaped {
            escaped = false;
        } else if b == b'\\' && quote != Some(b'\'') {
            escaped = true;
        } else if quote == Some(b) {
            quote = None;
        } else if quote.is_none() && matches!(b, b'\'' | b'"') {
            quote = Some(b);
        } else {
            return quote.is_none() && b.is_ascii_whitespace();
        }
        false
    })
    .filter(|word| !word.is_empty())
    .collect()
}

/// Completion with Tab; the server suggests the words, except for local paths.
struct Complete<'a>(&'a RefCell<Shell>);

impl Helper for Complete<'_> {}
impl Hinter for Complete<'_> {
    type Hint = String;
}
impl Highlighter for Complete<'_> {}
impl Validator for Complete<'_> {}

impl Completer for Complete<'_> {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let (start, word, is_command) = last_word(&line[..pos]);
        let before = words(&line.as_bytes()[..start]);
        if matches!(before[..], [b"upload"] | [b"download", _]) {
            return FilenameCompleter::new().complete(line, pos, ctx);
        }
        let variable = word.strip_prefix('$');
        let quoted =
            String::from_utf8_lossy(&quote(variable.unwrap_or(&word).as_bytes())).into_owned();
        let command = if variable.is_some() {
            format!("compgen -v -P '$' -- {quoted}")
        } else if is_command && !word.contains('/') {
            if word.is_empty() {
                return Ok((start, Vec::new()));
            }
            format!("compgen -c -W 'download edit exit upload' -- {quoted}")
        } else {
            format!("compgen -d -S / -- {quoted}; compgen -f -- {quoted}")
        };
        let mut shell = self.0.borrow_mut();
        let state = shell.state.clone();
        let output = shell.execute(format!("{{ {command}; }} 2>/dev/null").as_bytes(), None)?;
        shell.state = state;

        // Not valid UTF-8 or with control characters: cannot be put into the line.
        let words: BTreeSet<&str> = output
            .split(|&b| b == b'\n')
            .filter_map(|word| std::str::from_utf8(word).ok())
            .filter(|word| !word.is_empty() && !word.contains(char::is_control))
            .collect();
        let mut pairs: Vec<Pair> = words
            .iter()
            // Directories come with a slash and without it.
            .filter(|word| !words.contains(format!("{word}/").as_str()))
            .map(|word| Pair {
                display: match word.trim_end_matches('/').rfind('/') {
                    Some(slash) => word[slash + 1..].to_string(),
                    None => word.to_string(),
                },
                replacement: match variable {
                    Some(_) => word.to_string(),
                    None => escape(word),
                },
            })
            .collect();
        if let [only] = &mut pairs[..] {
            if !only.replacement.ends_with('/') {
                only.replacement.push(' ');
            }
        }
        Ok((start, pairs))
    }
}

/// The word at the end of `line`: where it starts, its value without quotes and
/// backslashes, and whether it is the name of a command.
fn last_word(line: &str) -> (usize, String, bool) {
    let (mut start, mut word, mut is_command) = (0, String::new(), true);
    let (mut quote, mut escaped) = (None, false);
    for (i, c) in line.char_indices() {
        if escaped {
            escaped = false;
            word.push(c);
        } else if c == '\\' && quote != Some('\'') {
            escaped = true;
        } else if quote == Some(c) {
            quote = None;
        } else if quote.is_none() && matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if quote.is_none() && (c.is_whitespace() || "|&;()<>=".contains(c)) {
            is_command = "|&;(".contains(c) || (is_command && c != '=' && word.is_empty());
            start = i + c.len_utf8();
            word.clear();
        } else {
            word.push(c);
        }
    }
    (start, word, is_command)
}

/// `word` with a backslash before every character special for the shell; `~/` stays.
fn escape(word: &str) -> String {
    let mut out = String::new();
    for (i, c) in word.char_indices() {
        let plain = c.is_alphanumeric() || "/._-+,:@%".contains(c) || (c == '~' && i == 0);
        if !plain {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The command with the state restored before it and saved after it, even if the command
/// calls `exit` or has a syntax error. `set -a` exports every variable: only exported ones
/// are in the state. If the directory is gone, the command must not run in another one.
fn script(state: &State, command: &[u8], mark: &str) -> Vec<u8> {
    let vars = quote(&state.vars);
    let mut save = b"set -- $?; export -p > ".to_vec();
    save.extend(&vars);
    write!(save, r#"; printf "%s\n" {mark} "$1" "$PWD"; exit 0"#).expect("a Vec takes it all");
    // The variables come after cd, as they have the OLDPWD that `cd -` needs.
    let script = [
        b"exec 2>&1; trap ",
        &quote(&save)[..],
        b" EXIT; cd ",
        &quote(&state.dir),
        b"; set -- $?; . ",
        &vars,
        b"; [ $1 = 0 ] || { cd /; exit 1; }; set -a; set --; (exit ",
        &state.status,
        b"); eval ",
        &quote(command),
    ]
    .concat();
    // Scripts meant to be sourced often need bash.
    [
        b"exec $(command -v bash || echo sh) -c ",
        &quote(&script)[..],
    ]
    .concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_word_is_found() {
        for (line, start, word, is_command) in [
            ("", 0, "", true),
            ("gps", 0, "gps", true),
            ("  gps", 2, "gps", true),
            ("ls /u", 3, "/u", false),
            ("ls ", 3, "", false),
            ("ls | gr", 5, "gr", true),
            ("ls | gr ", 8, "", false),
            (r"cat my\ fi", 4, "my fi", false),
            ("cat 'my fi", 4, "my fi", false),
            ("cat \"it's", 4, "it's", false),
            ("x --file=/u", 9, "/u", false),
            ("cat < /u", 6, "/u", false),
        ] {
            assert_eq!(
                last_word(line),
                (start, word.to_string(), is_command),
                "{line}"
            );
        }
    }

    #[test]
    fn line_is_split_into_words() {
        let split = words(br#" upload  a\ b  "c d"'e "f' $x "#);
        let want: [&[u8]; 4] = [b"upload", br"a\ b", br#""c d"'e "f'"#, b"$x"];
        assert_eq!(split, want);
    }

    #[test]
    fn special_characters_are_escaped() {
        assert_eq!(escape("~/it's $1"), r"~/it\'s\ \$1");
    }
}
