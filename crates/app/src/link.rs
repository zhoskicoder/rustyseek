//! Talks with the service in a thread of its own, because the window must not wait for it.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustyseek_wire::{Drive, Found, Item, LONGEST_REPLY, Reply, Request, Search, VERSION, receive};

/// What the window wants to know. The number tells which question an answer belongs to.
#[derive(Clone, Debug, PartialEq)]
pub enum Ask {
    Search(u64, Search),
    /// The last part is what [`Request::List`] calls `before`.
    List(u64, Search, Option<(u32, [u64; 2])>),
    Page {
        list: u32,
        offset: u64,
        limit: u32,
    },
    Forget,
    Status,
    Unreadable(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Connected,
    /// There is no connection, for this reason. It is tried again.
    Lost(String),
    Found(u64, Found),
    /// See [`Reply::Listed`].
    Listed {
        number: u64,
        list: u32,
        offset: u64,
        found: Found,
        lines: [Option<u64>; 2],
    },
    Page {
        list: u32,
        offset: u64,
        items: Vec<Option<Item>>,
    },
    Outdated(u32),
    Status {
        changes: u64,
        drives: Vec<Drive>,
    },
    Unreadable(String, Vec<(String, String)>),
    /// Something was done that has no result.
    Done,
}

/// A connection to the service.
pub trait Stream: Read + Write + Send {}

impl<T: Read + Write + Send> Stream for T {}

/// Makes a new connection.
pub type Connect = Box<dyn FnMut() -> io::Result<Box<dyn Stream>> + Send>;

/// Connects with the service on this PC, and starts it if it does not run.
pub fn to_service() -> Connect {
    /// Also known to the installer.
    const SERVICE: &str = "RustySeek";
    const START_AGAIN: Duration = Duration::from_secs(10);
    let mut started: Option<Instant> = None;
    Box::new(move || {
        let error = match rustyseek_win::connect() {
            Ok(pipe) => return Ok(Box::new(pipe)),
            Err(error) => error,
        };
        if error.kind() == io::ErrorKind::NotFound && started.is_none_or(|at| at.elapsed() > START_AGAIN) {
            started = Some(Instant::now());
            // Windows does this by itself, but gives up when it had to do it too often.
            let _ = rustyseek_win::ask_service_to_start(SERVICE);
        }
        Err(error)
    })
}

/// How long to wait before the next attempt to connect.
const TRY_AGAIN: Duration = Duration::from_millis(500);

#[derive(Default)]
struct Waiting {
    asks: VecDeque<Ask>,
    is_over: bool,
}

#[derive(Default)]
struct Queue {
    waiting: Mutex<Waiting>,
    changed: Condvar,
}

/// Whatever is asked is answered later through the function given to [`Link::start`].
pub struct Link(Arc<Queue>);

impl Link {
    pub fn start(connect: Connect, answer: impl Fn(Answer) + Send + 'static) -> io::Result<Self> {
        let queue = Arc::new(Queue::default());
        let own = queue.clone();
        let work = move || {
            // Somebody waits for every answer that it passes on.
            rustyseek_win::Hurry::for_ever();
            work(&own, connect, answer);
        };
        std::thread::Builder::new().name("service".into()).spawn(work)?;
        Ok(Self(queue))
    }

    pub fn ask(&self, ask: Ask) {
        let mut waiting = self.0.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        add(&mut waiting.asks, ask);
        self.0.changed.notify_one();
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.0.waiting.lock().unwrap_or_else(PoisonError::into_inner).is_over = true;
        self.0.changed.notify_one();
    }
}

/// Questions that nobody wants answered any more are dropped. Somebody who types fast needs only the
/// results for the last letter.
fn add(waiting: &mut VecDeque<Ask>, ask: Ask) {
    /// Pages to load after fast scrolling.
    const MOST_PAGES: usize = 4;
    match &ask {
        Ask::Search(..) => waiting.retain(|other| !matches!(other, Ask::Search(..))),
        // The pages belong to the list before.
        Ask::List(..) | Ask::Forget => waiting.retain(|other| !matches!(other, Ask::List(..) | Ask::Page { .. } | Ask::Forget)),
        Ask::Page { .. } => {
            waiting.retain(|other| *other != ask);
            let mut others = waiting.iter().filter(|other| matches!(other, Ask::Page { .. })).count();
            waiting.retain(|other| {
                let is_old = matches!(other, Ask::Page { .. }) && others >= MOST_PAGES;
                others -= usize::from(is_old);
                !is_old
            });
        }
        Ask::Status | Ask::Unreadable(_) => waiting.retain(|other| *other != ask),
    }
    waiting.push_back(ask);
}

fn work(queue: &Queue, mut connect: Connect, answer: impl Fn(Answer)) {
    let lock = || queue.waiting.lock().unwrap_or_else(PoisonError::into_inner);
    let mut last_problem = None;
    'connections: loop {
        let problem = match greet(&mut connect) {
            Ok(mut pipe) => {
                last_problem = None;
                answer(Answer::Connected);
                loop {
                    let mut waiting = lock();
                    let ask = loop {
                        if waiting.is_over {
                            break 'connections;
                        }
                        match waiting.asks.pop_front() {
                            Some(ask) => break ask,
                            None => waiting = queue.changed.wait(waiting).unwrap_or_else(PoisonError::into_inner),
                        }
                    };
                    drop(waiting);
                    match exchange(&mut *pipe, &ask) {
                        Ok(reply) => answer(reply),
                        Err(error) => {
                            let is_wanted = |ask: &Ask| matches!(ask, Ask::Search(..) | Ask::List(..));
                            let mut waiting = lock();
                            // Its answer is still wanted, unless there is a newer question.
                            if is_wanted(&ask) && !waiting.asks.iter().any(is_wanted) {
                                waiting.asks.push_front(ask);
                            }
                            break explain(&error);
                        }
                    }
                }
            }
            Err(error) => explain(&error),
        };
        // Once is enough.
        if last_problem.as_ref() != Some(&problem) {
            answer(Answer::Lost(problem.clone()));
            last_problem = Some(problem);
        }
        let waiting = lock();
        if waiting.is_over {
            break;
        }
        let is_waiting = |waiting: &mut Waiting| !waiting.is_over;
        drop(queue.changed.wait_timeout_while(waiting, TRY_AGAIN, is_waiting));
    }
}

fn explain(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::NotFound => "The RustySeek service is not running".into(),
        // All places for programs of this user are taken.
        _ if error.raw_os_error() == Some(231) => "The RustySeek service is busy".into(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe => "The RustySeek service has stopped".into(),
        _ => format!("The RustySeek service does not answer: {error}"),
    }
}

fn greet(connect: &mut Connect) -> io::Result<Box<dyn Stream>> {
    let mut pipe = connect()?;
    match talk(&mut *pipe, &Request::Hello { version: VERSION })? {
        Reply::Hello { version: VERSION } => Ok(pipe),
        Reply::Hello { .. } => Err(io::Error::other("it has another version. Restart the PC to finish the update")),
        _ => Err(io::Error::other("it speaks another language")),
    }
}

fn talk(pipe: &mut dyn Stream, request: &Request) -> io::Result<Reply> {
    pipe.write_all(&request.encode())?;
    let message = receive(|buffer| pipe.read(buffer), LONGEST_REPLY)?.ok_or(io::ErrorKind::UnexpectedEof)?;
    Reply::decode(&message).map_err(io::Error::other)
}

fn exchange(pipe: &mut dyn Stream, ask: &Ask) -> io::Result<Answer> {
    let request = match ask.clone() {
        Ask::Search(_, search) => Request::Search(search),
        Ask::List(_, search, before) => Request::List { search, before },
        Ask::Page { list, offset, limit } => Request::Page { list, offset, limit },
        Ask::Forget => Request::Forget,
        Ask::Status => Request::Status,
        Ask::Unreadable(mount) => Request::Unreadable { mount },
    };
    let reply = talk(pipe, &request)?;
    Ok(match (ask, reply) {
        (Ask::Search(number, _), Reply::Found(found)) => Answer::Found(*number, found),
        (Ask::List(number, ..), Reply::Listed { list, offset, found, lines }) => {
            Answer::Listed { number: *number, list, offset, found, lines }
        }
        (Ask::Page { .. }, Reply::Page { list, offset, items }) => Answer::Page { list, offset, items },
        (Ask::Page { .. }, Reply::Outdated { list }) => Answer::Outdated(list),
        (Ask::Forget, Reply::Done) => Answer::Done,
        (Ask::Status, Reply::Status { changes, drives }) => Answer::Status { changes, drives },
        (Ask::Unreadable(mount), Reply::Unreadable(all)) => Answer::Unreadable(mount.clone(), all),
        (_, Reply::Refused(why)) => return Err(io::Error::other(why)),
        _ => return Err(io::Error::other("it answers something else")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_last_letter_matters() {
        let mut waiting = VecDeque::new();
        let search = |number| Ask::Search(number, Search::default());
        [search(1), Ask::Status, search(2), Ask::Status, search(3)].into_iter().for_each(|ask| add(&mut waiting, ask));
        assert_eq!(waiting, [Ask::Status, search(3)]);
        let page = |offset| Ask::Page { list: 1, offset, limit: 1 };
        (0..9).chain([6]).for_each(|offset| add(&mut waiting, page(offset)));
        assert_eq!(waiting.iter().skip(2).cloned().collect::<Vec<_>>(), [page(5), page(7), page(8), page(6)]);
        let list = Ask::List(4, Search::default(), None);
        add(&mut waiting, list.clone());
        assert_eq!(waiting, [Ask::Status, search(3), list]);
    }

    #[test]
    fn problems_are_explained() {
        assert_eq!(explain(&io::ErrorKind::NotFound.into()), "The RustySeek service is not running");
        assert_eq!(explain(&io::ErrorKind::UnexpectedEof.into()), "The RustySeek service has stopped");
        assert!(explain(&io::Error::from_raw_os_error(231)).contains("busy"));
    }

    /// Ends after a number of answers.
    struct Weak(usize, VecDeque<u8>);

    impl Write for Weak {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self.0.checked_sub(1).ok_or(io::ErrorKind::BrokenPipe)?;
            let reply = match Request::decode(&bytes[4..]).unwrap() {
                Request::Hello { version } => Reply::Hello { version },
                _ => Reply::Found(Found::default()),
            };
            self.1.extend(reply.encode());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Read for Weak {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.1.read(buffer)
        }
    }

    #[test]
    fn a_lost_connection_is_made_again() {
        let (sender, answers) = std::sync::mpsc::channel();
        let mut lives = [None, Some(2), Some(9)].into_iter();
        let connect = move || match lives.next() {
            Some(Some(life)) => Ok(Box::new(Weak(life, VecDeque::new())) as Box<dyn Stream>),
            _ => Err(io::ErrorKind::NotFound.into()),
        };
        let link = Link::start(Box::new(connect), move |answer| sender.send(answer).unwrap()).unwrap();
        let next = || answers.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(next(), Answer::Lost(why) if why.contains("not running")));
        link.ask(Ask::Search(1, Search::default()));
        assert_eq!([next(), next()], [Answer::Connected, Answer::Found(1, Found::default())]);
        // The service ends before it can answer this one, so it is asked again.
        link.ask(Ask::Search(2, Search::default()));
        assert!(matches!(next(), Answer::Lost(why) if why.contains("stopped")));
        assert_eq!([next(), next()], [Answer::Connected, Answer::Found(2, Found::default())]);
    }
}
