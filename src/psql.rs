//! Запуск psql: команда с аргументами берётся из переменной окружения PGFILE_PSQL.

use std::io::{self, Write};
use std::process::{ChildStdout, Command, Stdio};
use std::thread;

/// Настройки идут через stdin, а не аргументами: так они действуют, даже если команда
/// пользователя заканчивается именем базы, после которого psql может не разобрать флаги.
const SETTINGS: &[u8] = b"\\set ON_ERROR_STOP on
\\set QUIET on
\\pset format unaligned
\\pset tuples_only on
";

/// Запускает psql, передаёт ему SQL из `script`, а его вывод отдаёт в `output`.
///
/// Запись идёт в отдельном потоке, чтобы не зависнуть, когда заполнены оба канала.
pub fn run<T>(
    script: impl FnOnce(&mut dyn Write) -> io::Result<()> + Send,
    output: impl FnOnce(ChildStdout) -> io::Result<T>,
) -> io::Result<T> {
    // Команду разбирает sh, поэтому в ней работают кавычки: `ssh host psql "my db"`.
    let mut shell = std::env::var_os("PGFILE_PSQL").unwrap_or_else(|| "psql".into());
    shell.push(" \"$@\"");
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(shell)
        .args(["sh", "-X"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("stdin открыт как pipe");
    let stdout = child.stdout.take().expect("stdout открыт как pipe");

    let (sent, received) = thread::scope(|s| {
        let writer = s.spawn(move || {
            stdin.write_all(SETTINGS)?;
            script(&mut stdin)
        });
        let received = output(stdout);
        (writer.join().expect("поток записи не паникует"), received)
    });
    let status = child.wait()?;

    // BrokenPipe значит, что psql завершился раньше времени: причина в его коде возврата.
    let (sent, broken) = match sent {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => (Ok(()), Err(e)),
        sent => (sent, Ok(())),
    };
    sent?;
    let received = received?;
    if !status.success() {
        // Текст самой ошибки psql уже вывел в stderr.
        return Err(io::Error::other(format!(
            "psql завершился с ошибкой ({status})"
        )));
    }
    broken.map(|()| received)
}
