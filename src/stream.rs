//! `pgshell stream`: a command that runs on the server while its input and output flow.
//!
//! # Parts
//!
//! The command outlives the queries, so a daemon on the server owns it. `pgshell_stream_start`
//! in script/tools.sql starts the daemon, and `pgshell_stream` talks to it. Only the session that
//! has started the command can control it. The queries of a session run one by one, so both
//! directions share its time.
//!
//! Here the main thread asks the server for news over and over, see [`exchange`]. Three more
//! threads move data between the local streams and the queues, so a slow one of them holds up only
//! itself. [`Flow`] decides what comes next. It does no input or output and gets the time from
//! outside, so its tests need neither a server nor real minutes.
//!
//! # Exchange
//!
//! One query passes on a part of the input and brings the output that is ready, as far as there is
//! room for them. Input leaves its queue only when the server has accepted it. If an answer is
//! lost, it is unknown what the command has got, so the stream ends with an error: sending the
//! data or starting the command again could repeat what has already been done.
//!
//! The exit code is returned once the command has exited, both outputs have ended and all that
//! came from them has been written. Outputs that are closed do not yet mean success.
//!
//! # Memory
//!
//! A block has at most `C = min(PGSHELL_CHUNK, 48000)` bytes, so that a query or an answer fits
//! into 64 KiB with its Base64. Each side has three queues of `2C`, so at most `6C` or 288000
//! bytes of data. While a queue is full, its source is not read, and the other streams go on.
//! Nothing is kept on disk, and nothing is dropped unless the stream fails.
//!
//! The length of a stream does not matter: with 1 GiB, as with 32 MiB, the daemon took about 4 MiB
//! of memory and the client about 9 MiB.
//!
//! # Time limits
//!
//! | Event | Time | Who acts | Action |
//! |---|---|---|---|
//! | there was no query | 5 s, [`SILENCE`] | client | makes one to show that it is alive |
//! | the server does not answer | 30 s, [`ANSWER`] | client | gives up |
//! | there was no request | 30 s | daemon | stops the command |
//! | the backend of the session is gone | 1 s | daemon | stops the command |
//! | a full queue gives up no byte | 60 s, [`STUCK`] | client | stops the command |
//! | after the exit an output is open but silent | 60 s, [`STUCK`] | client | stops what is left |
//! | the command goes on after `TERM` | 5 s | daemon | sends `KILL` |
//!
//! Each full queue has a timer of its own, which progress of another stream does not reset. The
//! command itself may be silent for any time. `statement_timeout` limits a query, not the command.
//!
//! # Stopping
//!
//! The daemon signals the process group of the command, so a process that has left the group goes
//! on. If it does not confirm within [`STOP`] that the group is gone, the state of the command is
//! unknown, and the client says so. Ctrl+C in a terminal also reaches psql. The session is then
//! usually lost, and the daemon stops the command by itself.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, IsTerminal, Read, Write};
use std::num::NonZeroU32;
use std::os::fd::AsFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use crate::commands::{at, decode_chunk, literal};
use crate::psql::{self, Link, TICK};
use crate::{base64, DEFAULT_CHUNK};

/// How long to wait for an answer to a query. By then the server has stopped the command, as
/// it has not heard from us either.
const ANSWER: Duration = Duration::from_secs(30);
/// After this time without a query, one is made only to show that we are alive.
const SILENCE: Duration = Duration::from_secs(5);
/// How long a queue may stay full, and how long a process that the command left behind may
/// keep its output open without writing.
const STUCK: Duration = Duration::from_secs(60);
/// How long to wait until the server confirms that the command has been stopped.
const STOP: Duration = Duration::from_secs(15);
/// How long a query waits for news on the server: longer and longer while there are none, as
/// each query starts a process there. Local input waits for the end of the query.
const WAIT: [Duration; 2] = [Duration::from_millis(20), Duration::from_millis(500)];
/// A pipe takes a block of this size at once, so each write is progress of a slow reader.
const PIPE_BLOCK: usize = 4096;

const NAMES: [&str; 3] = ["stdin", "stdout", "stderr"];

static INTERRUPT: AtomicBool = AtomicBool::new(false);

/// Runs a shell command on the server, connects its streams with ours and returns its exit
/// code.
pub fn stream(command: &OsStr, chunk: NonZeroU32) -> io::Result<u8> {
    let size = block_size(chunk);
    catch_signals();
    let mut link = Link::open(ANSWER, &INTERRUPT)?;
    let id = psql::unique_id();
    let mut start = format!("pgshell_stream_start('{id}', ").into_bytes();
    start.extend(literal(command));
    start.extend(format!(", {size})").as_bytes());
    let shared = Arc::new(Shared {
        flow: Mutex::new(Flow::new(size, Instant::now())),
        changed: Condvar::new(),
    });
    let result = match link.ask(&start, ANSWER, &INTERRUPT) {
        Ok(None) => return Err(io::Error::other(
            "the server did not start the command; after an update of pgshell, run pgshell init",
        )),
        Ok(Some(_)) => {
            // A command that waits for input would look like a connection that hangs.
            if io::stdin().is_terminal() {
                eprintln!("pgshell: the command has started, Ctrl+D ends its input");
            }
            let [stdin, stdout, stderr] = [
                io::stdin().as_fd().try_clone_to_owned(),
                io::stdout().as_fd().try_clone_to_owned(),
                io::stderr().as_fd().try_clone_to_owned(),
            ];
            // The files, unlike io::stdin and io::stdout, have no buffers of their own.
            let (stdin, stdout, stderr) =
                (File::from(stdin?), File::from(stdout?), File::from(stderr?));
            let [a, b, c] = [&shared, &shared, &shared].map(Arc::clone);
            thread::spawn(move || a.read(stdin));
            thread::spawn(move || b.write(1, stdout));
            thread::spawn(move || c.write(2, stderr));
            exchange(&mut link, &id, &shared)
        }
        Err(e) => Err(e),
    };
    result.map_err(|e| {
        let state = if shared.lock().finished() {
            "the command has finished"
        } else if stop(&mut link, &id) {
            "the command has been stopped"
        } else {
            "the state of the command is unknown"
        };
        // Ctrl+C in a terminal also ends psql, and that is no news.
        let cause = if INTERRUPT.load(Ordering::Relaxed) {
            "interrupted".into()
        } else {
            e.to_string()
        };
        io::Error::other(format!("{cause}; {state}, its output may be incomplete"))
    })
}

/// By default a query with a block, as well as an answer, fits into 64 KiB.
fn block_size(chunk: NonZeroU32) -> usize {
    chunk.min(DEFAULT_CHUNK).get() as usize
}

/// Passes data in both directions until the command and its output end. Nothing is sent
/// twice: if an answer is lost, it is unknown what the command has already got.
fn exchange(link: &mut Link, id: &str, shared: &Shared) -> io::Result<u8> {
    let mut flow = shared.lock();
    loop {
        if INTERRUPT.load(Ordering::Relaxed) {
            return Err(io::Error::other("interrupted"));
        }
        match flow.next(Instant::now())? {
            Step::Done(status) => return Ok(status),
            Step::Wait => flow = shared.changed.wait_timeout(flow, TICK).unwrap().0,
            Step::Ask(request) => {
                drop(flow);
                let answer = link.ask(&request.sql(id), ANSWER, &INTERRUPT)?;
                let answer =
                    answer.ok_or_else(|| io::Error::other("the server reported an error"))?;
                flow = shared.lock();
                flow.answer(&answer, Instant::now())?;
                shared.changed.notify_all();
            }
        }
    }
}

/// Stops the command; returns whether the server has confirmed that it is gone.
fn stop(link: &mut Link, id: &str) -> bool {
    let start = Instant::now();
    while start.elapsed() < STOP {
        let sql = format!("pgshell_stream('{id}', '', 'stop 500')");
        let answer = link.ask(sql.as_bytes(), STOP / 3, &AtomicBool::new(false));
        match answer.map(|answer| answer.map(|line| Answer::parse(&line))) {
            Ok(Some(Ok(answer))) if answer.stopped == 2 => return true,
            Ok(Some(Ok(_))) => {}
            _ => return false,
        }
    }
    false
}

/// Bytes on their way in one direction.
struct Queue {
    bytes: VecDeque<u8>,
    limit: usize,
    /// Nothing more will come into the queue.
    eof: bool,
    full_since: Option<Instant>,
}

impl Queue {
    fn new(limit: usize) -> Self {
        Queue {
            bytes: VecDeque::new(),
            limit,
            eof: false,
            full_since: None,
        }
    }

    fn room(&self) -> usize {
        self.limit - self.bytes.len()
    }

    fn put(&mut self, data: &[u8], now: Instant) {
        assert!(data.len() <= self.room());
        self.bytes.extend(data);
        if !data.is_empty() && self.room() == 0 {
            self.full_since = Some(now);
        }
    }

    /// The first bytes, which stay in the queue until they are accepted.
    fn head(&self, max: usize) -> Vec<u8> {
        self.bytes.iter().take(max).copied().collect()
    }

    fn accepted(&mut self, count: usize) {
        self.bytes.drain(..count);
        if count > 0 {
            self.full_since = None;
        }
    }
}

/// The state of the exchange. It gets the time from outside, for the tests.
struct Flow {
    size: usize,
    /// In the order of NAMES.
    queues: [Queue; 3],
    /// Bytes of input: how many the server has accepted, how many the last query had, and
    /// how many more the server can take.
    accepted: i64,
    sent: usize,
    room: usize,
    eof_sent: bool,
    status: Option<u8>,
    /// The time of the last answer, and of the last output or the exit of the command.
    answered: Instant,
    output: Instant,
    wait: Duration,
    /// An error of a local stream.
    failure: Option<io::Error>,
}

enum Step {
    Ask(Request),
    /// Until a local stream makes progress.
    Wait,
    Done(u8),
}

#[derive(Debug, PartialEq)]
struct Request {
    input: Vec<u8>,
    eof: bool,
    /// Whether there is more input than the server can take.
    more: bool,
    room: [usize; 2],
    wait: Duration,
}

impl Request {
    fn sql(&self, id: &str) -> Vec<u8> {
        let mut sql = format!("pgshell_stream('{id}', '").into_bytes();
        base64::encode(&mut sql, &self.input);
        let [stdout, stderr] = self.room;
        let (more, eof) = (u8::from(self.more), u8::from(self.eof));
        let wait = self.wait.as_millis();
        sql.extend(format!("', 'poll {stdout} {stderr} {more} {eof} {wait}')").as_bytes());
        sql
    }
}

/// See pgshell_stream in script/tools.sql.
struct Answer {
    accepted: i64,
    room: i64,
    status: i64,
    eof: [bool; 2],
    stopped: i64,
    output: [Vec<u8>; 2],
}

impl Answer {
    fn parse(line: &[u8]) -> io::Result<Self> {
        let bad = || {
            let line = String::from_utf8_lossy(&line[..line.len().min(200)]);
            io::Error::other(format!("unexpected answer of the server: {line}"))
        };
        let fields: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
        let [head @ .., stdout, stderr] = &fields[..] else {
            return Err(bad());
        };
        let numbers: Option<Vec<i64>> = head
            .iter()
            .map(|n| std::str::from_utf8(n).ok()?.parse().ok())
            .collect();
        let Some([accepted, room, status, out, err, stopped]) = numbers.as_deref() else {
            return Err(bad());
        };
        let mut output = [Vec::new(), Vec::new()];
        decode_chunk(&mut output[0], stdout)?;
        decode_chunk(&mut output[1], stderr)?;
        Ok(Answer {
            accepted: *accepted,
            room: *room,
            status: *status,
            eof: [*out == 1, *err == 1],
            stopped: *stopped,
            output,
        })
    }
}

impl Flow {
    fn new(size: usize, now: Instant) -> Self {
        Flow {
            size,
            queues: [(); 3].map(|()| Queue::new(2 * size)),
            accepted: 0,
            sent: 0,
            room: 2 * size,
            eof_sent: false,
            status: None,
            answered: now,
            output: now,
            wait: WAIT[0],
            failure: None,
        }
    }

    /// The server has nothing more for us.
    fn finished(&self) -> bool {
        self.status.is_some() && self.queues[1].eof && self.queues[2].eof
    }

    fn next(&mut self, now: Instant) -> io::Result<Step> {
        if let Some(e) = self.failure.take() {
            return Err(e);
        }
        let stuck = |since: Instant| now.duration_since(since) >= STUCK;
        for (queue, name) in self.queues.iter().zip(NAMES) {
            // The rest of the input does not matter any more.
            if queue.full_since.is_some_and(stuck) && !(self.finished() && name == "stdin") {
                let limit = STUCK.as_secs();
                return Err(io::Error::other(format!(
                    "{name} has been blocked for {limit} s"
                )));
            }
        }
        let [stdin, stdout, stderr] = &self.queues;
        if let Some(status) = self.status {
            if self.finished() {
                let written = stdout.bytes.is_empty() && stderr.bytes.is_empty();
                return Ok(if written {
                    Step::Done(status)
                } else {
                    Step::Wait
                });
            }
            if stuck(self.output) {
                return Err(io::Error::other(format!(
                    "the command exited with {status}, but a process it started keeps its \
                     output open and has been silent for {} s",
                    STUCK.as_secs()
                )));
            }
        }

        let count = stdin.bytes.len().min(self.size).min(self.room);
        let more = stdin.bytes.len() > count;
        let eof = stdin.eof && stdin.bytes.is_empty() && !self.eof_sent;
        let room = [stdout, stderr].map(|queue| if queue.eof { 0 } else { queue.room() });
        // With both outputs closed there is still the exit code to wait for.
        let exit = stdout.eof && stderr.eof;
        let silence = now.duration_since(self.answered) >= SILENCE;
        if count == 0 && !more && !eof && room == [0, 0] && !exit && !silence {
            return Ok(Step::Wait);
        }
        let again = if more {
            self.room > count
        } else {
            stdin.eof && !eof && !self.eof_sent
        };
        let request = Request {
            input: stdin.head(count),
            eof,
            more,
            room,
            wait: if again { Duration::ZERO } else { self.wait },
        };
        self.sent = count;
        self.eof_sent |= eof;
        Ok(Step::Ask(request))
    }

    fn answer(&mut self, line: &[u8], now: Instant) -> io::Result<()> {
        let answer = Answer::parse(line)?;
        let taken = usize::try_from(answer.accepted - self.accepted);
        let taken = taken.ok().filter(|&count| count <= self.sent);
        let fits = |i: usize| answer.output[i].len() <= self.queues[i + 1].room();
        let Some(taken) = taken.filter(|_| fits(0) && fits(1)) else {
            return Err(io::Error::other("the server has lost count of the data"));
        };
        self.answered = now;
        self.accepted = answer.accepted;
        self.queues[0].accepted(taken);
        self.room = usize::try_from(answer.room).unwrap_or(0);
        if answer.room < 0 {
            // The command does not read any more.
            self.queues[0] = Queue::new(2 * self.size);
            self.queues[0].eof = true;
            self.eof_sent = true;
        }
        let mut news = taken > 0;
        for i in 0..2 {
            let queue = &mut self.queues[i + 1];
            queue.put(&answer.output[i], now);
            queue.eof |= answer.eof[i];
            if !answer.output[i].is_empty() {
                self.output = now;
                news = true;
            }
        }
        if self.status.is_none() && answer.status >= 0 {
            self.status = Some(answer.status as u8);
            self.output = now;
        }
        self.wait = if news {
            WAIT[0]
        } else {
            (self.wait * 2).min(WAIT[1])
        };
        if answer.stopped != 0 {
            return Err(io::Error::other("the server has stopped the command"));
        }
        Ok(())
    }
}

/// The state with which the threads work.
struct Shared {
    flow: Mutex<Flow>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Flow> {
        self.flow.lock().unwrap()
    }

    /// Puts the local input into its queue, reading only what fits there.
    fn read(&self, mut input: impl Read) {
        let mut block = vec![0; self.lock().size];
        loop {
            let full = |flow: &mut Flow| !flow.queues[0].eof && flow.queues[0].room() == 0;
            let flow = self.changed.wait_while(self.lock(), full).unwrap();
            let room = flow.queues[0].room().min(block.len());
            if flow.queues[0].eof {
                return;
            }
            drop(flow);
            let result = input.read(&mut block[..room]);
            let mut flow = self.lock();
            // The command may have closed its input meanwhile.
            if flow.queues[0].eof {
                return;
            }
            match result {
                Ok(0) => flow.queues[0].eof = true,
                Ok(count) => flow.queues[0].put(&block[..count], Instant::now()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    flow.failure = Some(at(Path::new(NAMES[0]), e));
                    return;
                }
            }
            self.changed.notify_all();
        }
    }

    /// Writes a queue to a local stream.
    fn write(&self, index: usize, mut output: impl Write) {
        loop {
            let empty = |flow: &mut Flow| {
                let queue = &flow.queues[index];
                queue.bytes.is_empty() && !queue.eof
            };
            let flow = self.changed.wait_while(self.lock(), empty).unwrap();
            let block = flow.queues[index].head(PIPE_BLOCK);
            drop(flow);
            if block.is_empty() {
                return;
            }
            let result = output.write(&block);
            let mut flow = self.lock();
            match result {
                Ok(count) => flow.queues[index].accepted(count),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    flow.failure = Some(at(Path::new(NAMES[index]), e));
                    return;
                }
            }
            self.changed.notify_all();
        }
    }
}

extern "C" {
    /// From libc, which std links anyway.
    fn signal(number: i32, handler: usize) -> usize;
}

/// The first signal stops the command, the second one ends us at once.
fn catch_signals() {
    const DEFAULT: usize = 0;
    const IGNORE: usize = 1;
    extern "C" fn interrupt(number: i32) {
        INTERRUPT.store(true, Ordering::Relaxed);
        // SAFETY: signal() may be called in a handler.
        unsafe { signal(number, DEFAULT) };
    }
    // SIGHUP, SIGINT and SIGTERM have the same numbers in all systems.
    for number in [1, 2, 15] {
        // SAFETY: the handler only does what is allowed in a handler.
        unsafe {
            // Keep what nohup has set.
            if signal(number, interrupt as extern "C" fn(i32) as usize) == IGNORE {
                signal(number, IGNORE);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    /// An answer of the server; `head` is all but the output.
    fn answer(head: &str, stdout: &[u8], stderr: &[u8]) -> Vec<u8> {
        let mut line = head.as_bytes().to_vec();
        for data in [stdout, stderr] {
            line.push(b' ');
            base64::encode(&mut line, data);
            line.extend(format!("|{}", data.len()).as_bytes());
        }
        line
    }

    fn asked(flow: &mut Flow, now: Instant) -> Request {
        match flow.next(now) {
            Ok(Step::Ask(request)) => request,
            Ok(Step::Wait) => panic!("waits"),
            Ok(Step::Done(status)) => panic!("done with {status}"),
            Err(e) => panic!("{e}"),
        }
    }

    fn error(flow: &mut Flow, now: Instant) -> String {
        match flow.next(now) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("no error"),
        }
    }

    #[test]
    fn block_has_a_limit() {
        for (chunk, size) in [(1, 1), (48_000, 48_000), (48_001, 48_000)] {
            assert_eq!(block_size(NonZeroU32::new(chunk).unwrap()), size);
        }
    }

    #[test]
    fn largest_query_and_answer_fit_into_64_kib() {
        let size = DEFAULT_CHUNK.get() as usize;
        let data: Vec<u8> = (0..=255).cycle().take(size).collect();
        let now = Instant::now();
        let mut flow = Flow::new(size, now);
        flow.queues[0].put(&data, now);
        flow.queues[0].put(&data, now);
        flow.accepted = i64::MAX - size as i64;
        let id = psql::unique_id();
        let sql = asked(&mut flow, now).sql(&id);
        // `select '<mark> ' || <sql>;` takes 100 bytes at most.
        assert!(sql.len() + 100 < 64 * 1024, "{}", sql.len());
        let head = format!("{} {} 255 1 1 0", i64::MAX, 2 * size);
        let line = answer(&head, &data[1..], &data[..1]);
        assert!(line.len() + 100 < 64 * 1024, "{}", line.len());
        flow.answer(&line, now).unwrap();
        assert_eq!(flow.queues[1].bytes, &data[1..]);
        assert_eq!(flow.queues[2].bytes, &data[..1]);
    }

    /// Accepts 0, 1 or 2 bytes at a time, and is interrupted in between.
    struct Slow(Vec<u8>, usize);

    impl Write for &mut Slow {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.1 += 1;
            if self.1 % 4 == 3 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let count = data.len().min(self.1 % 4);
            self.0.extend(&data[..count]);
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn queue_takes_two_blocks_and_gives_up_what_is_accepted() {
        let shared = Shared {
            flow: Mutex::new(Flow::new(4, Instant::now())),
            changed: Condvar::new(),
        };
        let mut source = &b"0123456789"[..];
        thread::scope(|s| {
            let reader = s.spawn(|| shared.read(&mut source));
            let full = |flow: &mut Flow| flow.queues[0].room() > 0;
            let mut flow = shared.changed.wait_while(shared.lock(), full).unwrap();
            assert_eq!(flow.queues[0].bytes, *b"01234567");
            // The thread waits for room, and then for the end of the input.
            flow.queues[0].accepted(0);
            assert!(flow.queues[0].full_since.is_some());
            flow.queues[0].accepted(3);
            assert!(flow.queues[0].full_since.is_none());
            drop(flow);
            shared.changed.notify_all();
            reader.join().unwrap();
        });
        assert_eq!(shared.lock().queues[0].bytes, *b"3456789");
        assert!(shared.lock().queues[0].eof);

        let mut slow = Slow(Vec::new(), 0);
        shared.lock().queues[1].put(b"abcdefgh", Instant::now());
        shared.lock().queues[1].eof = true;
        shared.write(1, &mut slow);
        assert_eq!(slow.0, b"abcdefgh");
        assert!(shared.lock().queues[1].bytes.is_empty());
    }

    #[test]
    fn full_queue_does_not_hold_up_the_others() {
        let now = Instant::now();
        let mut flow = Flow::new(4, now);
        flow.queues[0].put(b"input", now);
        asked(&mut flow, now);
        flow.answer(&answer("4 8 -1 0 0 0", b"12345678", b""), now)
            .unwrap();
        for _ in 0..2 {
            let request = asked(&mut flow, now);
            assert_eq!(request.room, [0, 8 - flow.queues[2].bytes.len()]);
            let accepted = 4 + request.input.len() as i64;
            let accepted = accepted.max(flow.accepted);
            flow.answer(
                &answer(&format!("{accepted} 8 -1 0 0 0"), b"", b"err."),
                now,
            )
            .unwrap();
        }
        assert!(flow.queues[0].bytes.is_empty());
        flow.queues[0].put(b"12345678", now);
        // 6 blocks, and more does not fit.
        assert_eq!(
            flow.queues.iter().map(|q| q.bytes.len()).sum::<usize>(),
            6 * 4
        );
        asked(&mut flow, now);
        assert!(flow
            .answer(&answer("5 8 -1 0 0 0", b"x", b""), now)
            .is_err());
    }

    #[test]
    fn end_of_input_is_sent_once_after_the_last_byte() {
        let now = Instant::now();
        let mut flow = Flow::new(4, now);
        flow.queues[0].put(b"input", now);
        flow.queues[0].eof = true;
        let request = asked(&mut flow, now);
        assert_eq!((&request.input[..], request.eof), (&b"inpu"[..], false));
        // Only a part is accepted; the rest is sent again.
        flow.answer(&answer("3 0 -1 0 0 0", b"", b""), now).unwrap();
        let request = asked(&mut flow, now);
        assert!(request.input.is_empty() && request.more && !request.eof);
        flow.answer(&answer("3 8 -1 0 0 0", b"", b""), now).unwrap();
        let request = asked(&mut flow, now);
        assert_eq!((&request.input[..], request.eof), (&b"ut"[..], false));
        assert_eq!(request.wait, Duration::ZERO);
        flow.answer(&answer("5 8 -1 0 0 0", b"", b""), now).unwrap();
        assert!(asked(&mut flow, now).eof);
        flow.answer(&answer("5 -1 -1 0 0 0", b"out", b""), now)
            .unwrap();
        assert!(!asked(&mut flow, now).eof);
    }

    #[test]
    fn command_that_stops_reading_ends_the_input() {
        let now = Instant::now();
        let mut flow = Flow::new(4, now);
        flow.queues[0].put(b"12345678", now);
        asked(&mut flow, now);
        flow.answer(&answer("4 -1 -1 0 0 0", b"", b""), now)
            .unwrap();
        let request = asked(&mut flow, now);
        assert!(request.input.is_empty() && !request.more && !request.eof);
        assert!(flow.queues[0].eof && flow.queues[0].full_since.is_none());
    }

    #[test]
    fn done_needs_the_status_and_all_output() {
        let now = Instant::now();
        for heads in [
            ["0 8 3 0 0 0", "0 8 3 1 1 0"],
            ["0 8 -1 1 1 0", "0 8 3 1 1 0"],
        ] {
            let mut flow = Flow::new(4, now);
            asked(&mut flow, now);
            flow.answer(&answer(heads[0], b"out", b"err"), now).unwrap();
            asked(&mut flow, now);
            flow.answer(&answer(heads[1], b"", b""), now).unwrap();
            for i in [1, 2] {
                assert!(matches!(flow.next(now), Ok(Step::Wait)));
                flow.queues[i].accepted(3);
            }
            assert!(matches!(flow.next(now), Ok(Step::Done(3))));
        }
    }

    #[test]
    fn wrong_answers_are_rejected() {
        let now = Instant::now();
        for line in [
            &answer("1 8 -1 0 0 0", b"", b"")[..], // more than was sent
            &answer("-1 8 -1 0 0 0", b"", b""),
            &answer("0 8 -1 0 0 1", b"", b""), // stopped, and not by us
            &answer("0 8 -1 0 0", b"", b""),
            b"0 8 -1 0 0 0 AQI=|3 |0", // cut
            b"",
        ] {
            let mut flow = Flow::new(4, now);
            asked(&mut flow, now);
            assert!(flow.answer(line, now).is_err());
        }
    }

    #[test]
    fn silence_is_broken_after_5_s() {
        let now = Instant::now();
        let mut flow = Flow::new(4, now);
        for i in [1, 2] {
            flow.queues[i].put(b"12345678", now);
        }
        assert!(matches!(flow.next(now + 5 * SECOND - TICK), Ok(Step::Wait)));
        assert_eq!(asked(&mut flow, now + 5 * SECOND).room, [0, 0]);
        flow.answer(&answer("0 8 -1 0 0 0", b"", b""), now + 5 * SECOND)
            .unwrap();
        assert!(matches!(flow.next(now + 9 * SECOND), Ok(Step::Wait)));
        asked(&mut flow, now + 10 * SECOND);
    }

    #[test]
    fn each_full_queue_has_its_own_60_s() {
        let now = Instant::now();
        for (i, name) in NAMES.iter().enumerate() {
            let mut flow = Flow::new(4, now);
            flow.queues[i].put(b"12345678", now);
            let other = &mut flow.queues[(i + 1) % 3];
            other.put(b"12345678", now);
            // Progress of the other queue, which is soon full again, is not ours.
            other.accepted(1);
            other.put(b"9", now + 59 * SECOND);
            assert!(flow.next(now + 60 * SECOND - TICK).is_ok());
            let e = error(&mut flow, now + 60 * SECOND);
            assert!(e.starts_with(name), "{e}");
            flow.queues[i].accepted(1);
            assert!(flow.next(now + 60 * SECOND).is_ok());
        }
    }

    #[test]
    fn output_left_open_has_60_s_after_the_exit() {
        let now = Instant::now();
        let mut flow = Flow::new(4, now);
        // While the command runs, it may be silent.
        asked(&mut flow, now + 3600 * SECOND);
        let exit = now + 3600 * SECOND;
        flow.answer(&answer("0 8 0 1 0 0", b"", b""), exit).unwrap();
        asked(&mut flow, exit + 59 * SECOND);
        flow.answer(&answer("0 8 0 1 0 0", b"", b"x"), exit + 59 * SECOND)
            .unwrap();
        flow.queues[2].accepted(1);
        asked(&mut flow, exit + 118 * SECOND);
        assert!(error(&mut flow, exit + 119 * SECOND).contains("exited with 0"));
    }
}
