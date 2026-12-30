//! What the window and the service say to each other over their pipe.
//!
//! The window asks, and the service answers each question once and in order. A message is its length
//! in 4 bytes, one byte for its kind, and its parts; numbers begin with their lowest byte. Neither side
//! trusts the other: whatever does not fit is an error, never a crash or a large piece of memory.
#![forbid(unsafe_code)]

use std::fmt;
use std::io::{self, ErrorKind};

/// Changes whenever a message does. An old window can meet a new service while an update is installed.
pub const VERSION: u32 = 1;
/// The longest question in bytes.
pub const LONGEST_REQUEST: usize = 1 << 16;
/// The longest answer in bytes.
pub const LONGEST_REPLY: usize = 16 << 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Order {
    #[default]
    Best,
    Name,
    Size,
    Date,
    Disk,
}

/// What to look for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Search {
    pub text: String,
    /// What the same keys mean in other keyboard layouts. If nothing is found for the text, the first of these
    /// that finds something counts.
    pub others: Vec<String>,
    pub order: Order,
    pub reverse: bool,
    pub show_hidden: bool,
    /// How many results to return at once.
    pub limit: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Has to come first.
    Hello { version: u32 },
    /// The best results.
    Search(Search),
    /// The beginning of a list of all results. The service keeps the list for [`Request::Page`].
    List {
        search: Search,
        /// The number of the list until now, and two of its lines that are wanted in the new one as well. The
        /// second one is the first on the screen: the answer contains the `limit` lines around it, counted
        /// from the beginning of the list, and as many after them.
        before: Option<(u32, [u64; 2])>,
    },
    /// Part of the last list.
    Page { list: u32, offset: u64, limit: u32 },
    /// The last list is not needed any more.
    Forget,
    /// What the drives are doing.
    Status,
    /// What could not be read on a drive.
    Unreadable { mount: String },
}

/// A file or folder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Item {
    /// In the form that `rustyseek_core::name` uses, which can express every Windows name.
    pub path: Vec<u8>,
    /// Where the name begins in the path.
    pub name: u16,
    pub size: u64,
    /// Seconds since 1970, or 0.
    pub modified: u32,
    pub is_folder: bool,
    pub is_hidden: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// Which text this is for: 0 is the text itself, and 1 the first of [`Search::others`].
    pub reading: u8,
    /// How many there are, not counting similar names.
    pub total: u64,
    /// How many there are with a typing mistake.
    pub similar: u64,
    /// How long it took to find them.
    pub micros: u32,
    /// What was not understood.
    pub notes: Vec<String>,
    pub items: Vec<Item>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Starting,
    /// The drive is being read, and how much of it is done in percent if that is known.
    Scanning(Option<u8>),
    CatchingUp,
    Current,
    Trouble(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drive {
    pub mount: String,
    pub label: String,
    pub file_system: String,
    pub state: State,
    /// Files and folders that this user may see, or found so far while there is no index yet.
    pub entries: u64,
    /// How many things on it could not be read.
    pub unreadable: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    Hello {
        version: u32,
    },
    Found(Found),
    /// Part of a new list, and its number.
    Listed {
        list: u32,
        /// The line of the first item in the answer.
        offset: u64,
        found: Found,
        /// Where the two lines from before are now.
        lines: [Option<u64>; 2],
    },
    /// Part of a list. What has been deleted since then is `None`.
    Page {
        list: u32,
        offset: u64,
        items: Vec<Option<Item>>,
    },
    /// The list is out of date and has to be asked for again.
    Outdated {
        list: u32,
    },
    Done,
    /// `changes` grows whenever something happens to the index.
    Status {
        changes: u64,
        drives: Vec<Drive>,
    },
    /// Paths and reasons.
    Unreadable(Vec<(String, String)>),
    /// The question cannot be answered, for this reason.
    Refused(String),
}

/// Somebody sent something that is not a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed;

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("the message makes no sense")
    }
}

impl std::error::Error for Malformed {}

struct Writer(Vec<u8>);

impl Writer {
    fn new(kind: u8) -> Self {
        Self(vec![0, 0, 0, 0, kind])
    }
    fn u8(&mut self, value: u8) {
        self.0.push(value);
    }
    fn u32(&mut self, value: u32) {
        self.0.extend(value.to_le_bytes());
    }
    fn u64(&mut self, value: u64) {
        self.0.extend(value.to_le_bytes());
    }
    fn bytes(&mut self, value: &[u8]) {
        self.u32(value.len() as u32);
        self.0.extend(value);
    }
    fn list<T>(&mut self, all: &[T], mut write: impl FnMut(&mut Self, &T)) {
        self.u32(all.len() as u32);
        all.iter().for_each(|one| write(self, one));
    }
    fn finish(mut self) -> Vec<u8> {
        let length = self.0.len() as u32 - 4;
        self.0[..4].copy_from_slice(&length.to_le_bytes());
        self.0
    }
    fn search(&mut self, search: &Search) {
        self.bytes(search.text.as_bytes());
        self.list(&search.others, |w, text| w.bytes(text.as_bytes()));
        self.u8(search.order as u8);
        self.u8(u8::from(search.reverse) | u8::from(search.show_hidden) << 1);
        self.u32(search.limit);
    }
    fn item(&mut self, item: &Item) {
        self.bytes(&item.path);
        self.0.extend(item.name.to_le_bytes());
        self.u64(item.size);
        self.u32(item.modified);
        self.u8(u8::from(item.is_folder) | u8::from(item.is_hidden) << 1);
    }
    fn found(&mut self, found: &Found) {
        self.u8(found.reading);
        self.u64(found.total);
        self.u64(found.similar);
        self.u32(found.micros);
        self.list(&found.notes, |w, note| w.bytes(note.as_bytes()));
        self.list(&found.items, Self::item);
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8], Malformed> {
        let (taken, rest) = self.0.split_at_checked(length).ok_or(Malformed)?;
        self.0 = rest;
        Ok(taken)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N], Malformed> {
        self.take(N)?.try_into().map_err(|_| Malformed)
    }
    fn u8(&mut self) -> Result<u8, Malformed> {
        self.array::<1>().map(|[byte]| byte)
    }
    fn u32(&mut self) -> Result<u32, Malformed> {
        self.array().map(u32::from_le_bytes)
    }
    fn u64(&mut self) -> Result<u64, Malformed> {
        self.array().map(u64::from_le_bytes)
    }
    fn bytes(&mut self) -> Result<Vec<u8>, Malformed> {
        let length = self.u32()?;
        self.take(length as usize).map(<[u8]>::to_vec)
    }
    fn text(&mut self) -> Result<String, Malformed> {
        String::from_utf8(self.bytes()?).map_err(|_| Malformed)
    }
    /// Two yes or no in one byte.
    fn flags(&mut self) -> Result<(bool, bool), Malformed> {
        match self.u8()? {
            flags @ 0..=3 => Ok((flags & 1 != 0, flags & 2 != 0)),
            _ => Err(Malformed),
        }
    }
    /// Something that may be missing.
    fn option<T>(&mut self, read: impl FnOnce(&mut Self) -> Result<T, Malformed>) -> Result<Option<T>, Malformed> {
        match self.u8()? {
            0 => Ok(None),
            1 => read(self).map(Some),
            _ => Err(Malformed),
        }
    }
    /// The length is not believed until the elements have been read.
    fn list<T>(&mut self, mut read: impl FnMut(&mut Self) -> Result<T, Malformed>) -> Result<Vec<T>, Malformed> {
        let length = self.u32()?;
        let mut all = Vec::new();
        for _ in 0..length {
            all.push(read(self)?);
        }
        Ok(all)
    }
    fn end<T>(self, message: T) -> Result<T, Malformed> {
        if self.0.is_empty() { Ok(message) } else { Err(Malformed) }
    }
    fn search(&mut self) -> Result<Search, Malformed> {
        let (text, others) = (self.text()?, self.list(Self::text)?);
        let order = match self.u8()? {
            0 => Order::Best,
            1 => Order::Name,
            2 => Order::Size,
            3 => Order::Date,
            4 => Order::Disk,
            _ => return Err(Malformed),
        };
        let (reverse, show_hidden) = self.flags()?;
        Ok(Search { text, others, order, reverse, show_hidden, limit: self.u32()? })
    }
    fn item(&mut self) -> Result<Item, Malformed> {
        let path = self.bytes()?;
        let name = u16::from_le_bytes(self.array()?);
        if usize::from(name) > path.len() {
            return Err(Malformed);
        }
        let (size, modified) = (self.u64()?, self.u32()?);
        let (is_folder, is_hidden) = self.flags()?;
        Ok(Item { path, name, size, modified, is_folder, is_hidden })
    }
    fn found(&mut self) -> Result<Found, Malformed> {
        Ok(Found {
            reading: self.u8()?,
            total: self.u64()?,
            similar: self.u64()?,
            micros: self.u32()?,
            notes: self.list(Self::text)?,
            items: self.list(Self::item)?,
        })
    }
}

impl Request {
    /// The whole message, ready to be sent.
    pub fn encode(&self) -> Vec<u8> {
        let kind = match self {
            Self::Hello { .. } => 0,
            Self::Search(_) => 1,
            Self::List { .. } => 2,
            Self::Page { .. } => 3,
            Self::Forget => 4,
            Self::Status => 5,
            Self::Unreadable { .. } => 6,
        };
        let mut w = Writer::new(kind);
        match self {
            Self::Hello { version } => w.u32(*version),
            Self::Search(search) => w.search(search),
            Self::List { search, before } => {
                w.search(search);
                w.u8(u8::from(before.is_some()));
                if let Some((list, lines)) = before {
                    w.u32(*list);
                    lines.iter().for_each(|line| w.u64(*line));
                }
            }
            Self::Page { list, offset, limit } => {
                w.u32(*list);
                w.u64(*offset);
                w.u32(*limit);
            }
            Self::Forget | Self::Status => {}
            Self::Unreadable { mount } => w.bytes(mount.as_bytes()),
        }
        w.finish()
    }

    /// Reads a message without its length.
    pub fn decode(message: &[u8]) -> Result<Self, Malformed> {
        let mut r = Reader(message);
        let request = match r.u8()? {
            0 => Self::Hello { version: r.u32()? },
            1 => Self::Search(r.search()?),
            2 => Self::List { search: r.search()?, before: r.option(|r| Ok((r.u32()?, [r.u64()?, r.u64()?])))? },
            3 => Self::Page { list: r.u32()?, offset: r.u64()?, limit: r.u32()? },
            4 => Self::Forget,
            5 => Self::Status,
            6 => Self::Unreadable { mount: r.text()? },
            _ => return Err(Malformed),
        };
        r.end(request)
    }
}

impl Reply {
    /// The whole message, ready to be sent.
    pub fn encode(&self) -> Vec<u8> {
        let kind = match self {
            Self::Hello { .. } => 0,
            Self::Found(_) => 1,
            Self::Listed { .. } => 2,
            Self::Page { .. } => 3,
            Self::Outdated { .. } => 4,
            Self::Done => 5,
            Self::Status { .. } => 6,
            Self::Unreadable(_) => 7,
            Self::Refused(_) => 8,
        };
        let mut w = Writer::new(kind);
        match self {
            Self::Hello { version } => w.u32(*version),
            Self::Found(found) => w.found(found),
            Self::Listed { list, offset, found, lines } => {
                w.u32(*list);
                w.u64(*offset);
                w.found(found);
                for line in lines {
                    w.u8(u8::from(line.is_some()));
                    line.iter().for_each(|line| w.u64(*line));
                }
            }
            Self::Page { list, offset, items } => {
                w.u32(*list);
                w.u64(*offset);
                w.list(items, |w, item| {
                    w.u8(u8::from(item.is_some()));
                    item.iter().for_each(|item| w.item(item));
                });
            }
            Self::Outdated { list } => w.u32(*list),
            Self::Done => {}
            Self::Status { changes, drives } => {
                w.u64(*changes);
                w.list(drives, |w, drive| {
                    [&drive.mount, &drive.label, &drive.file_system].into_iter().for_each(|text| w.bytes(text.as_bytes()));
                    w.u64(drive.entries);
                    w.u32(drive.unreadable);
                    match &drive.state {
                        State::Starting => w.u8(0),
                        State::Scanning(percent) => {
                            w.u8(1);
                            w.u8(percent.unwrap_or(u8::MAX));
                        }
                        State::CatchingUp => w.u8(2),
                        State::Current => w.u8(3),
                        State::Trouble(why) => {
                            w.u8(4);
                            w.bytes(why.as_bytes());
                        }
                    }
                });
            }
            Self::Unreadable(all) => w.list(all, |w, (path, reason)| {
                w.bytes(path.as_bytes());
                w.bytes(reason.as_bytes());
            }),
            Self::Refused(why) => w.bytes(why.as_bytes()),
        }
        w.finish()
    }

    /// Reads a message without its length.
    pub fn decode(message: &[u8]) -> Result<Self, Malformed> {
        let mut r = Reader(message);
        let reply = match r.u8()? {
            0 => Self::Hello { version: r.u32()? },
            1 => Self::Found(r.found()?),
            2 => Self::Listed {
                list: r.u32()?,
                offset: r.u64()?,
                found: r.found()?,
                lines: [r.option(Reader::u64)?, r.option(Reader::u64)?],
            },
            3 => Self::Page { list: r.u32()?, offset: r.u64()?, items: r.list(|r| r.option(Reader::item))? },
            4 => Self::Outdated { list: r.u32()? },
            5 => Self::Done,
            6 => Self::Status {
                changes: r.u64()?,
                drives: r.list(|r| {
                    let (mount, label, file_system) = (r.text()?, r.text()?, r.text()?);
                    let (entries, unreadable) = (r.u64()?, r.u32()?);
                    let state = match r.u8()? {
                        0 => State::Starting,
                        1 => State::Scanning(Some(r.u8()?).filter(|percent| *percent <= 100)),
                        2 => State::CatchingUp,
                        3 => State::Current,
                        4 => State::Trouble(r.text()?),
                        _ => return Err(Malformed),
                    };
                    Ok(Drive { mount, label, file_system, state, entries, unreadable })
                })?,
            },
            7 => Self::Unreadable(r.list(|r| Ok((r.text()?, r.text()?)))?),
            8 => Self::Refused(r.text()?),
            _ => return Err(Malformed),
        };
        r.end(reply)
    }
}

/// Reads one message without its length. `None` if the other side has disconnected between two
/// messages. `read` returns 0 at the end, like [`io::Read::read`].
pub fn receive(mut read: impl FnMut(&mut [u8]) -> io::Result<usize>, longest: usize) -> io::Result<Option<Vec<u8>>> {
    let mut fill = |buffer: &mut [u8]| -> io::Result<usize> {
        let mut at = 0;
        while at < buffer.len() {
            match read(&mut buffer[at..])? {
                0 => break,
                count => at += count,
            }
        }
        Ok(at)
    };
    let mut length = [0; 4];
    match fill(&mut length)? {
        0 => return Ok(None),
        4 => {}
        _ => return Err(ErrorKind::UnexpectedEof.into()),
    }
    let length = u32::from_le_bytes(length) as usize;
    if length > longest {
        return Err(io::Error::new(ErrorKind::InvalidData, Malformed));
    }
    let mut message = vec![0; length];
    if fill(&mut message)? < length {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok(Some(message))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found() -> Found {
        let item =
            |path: &str, name| Item { path: path.into(), name, size: u64::MAX, modified: 7, is_folder: name == 3, is_hidden: name != 3 };
        let odd = Item { path: vec![b'C', b':', b'\\', 0xED, 0xA0, 0x80], ..Item::default() };
        Found {
            reading: 2,
            total: 1 << 40,
            similar: 3,
            micros: 9,
            notes: vec!["ä".into()],
            items: vec![item(r"C:\a", 3), item(r"C:\b\отчёт", 5), odd],
        }
    }

    fn requests() -> Vec<Request> {
        let search = Search {
            text: "größe".into(),
            others: vec!["ukö´t".into(), String::new()],
            order: Order::Disk,
            reverse: true,
            show_hidden: false,
            limit: 100,
        };
        vec![
            Request::Hello { version: VERSION },
            Request::Search(search.clone()),
            Request::List { search: Search { order: Order::Best, show_hidden: true, ..search.clone() }, before: Some((3, [1 << 40, 0])) },
            Request::List { search, before: None },
            Request::Page { list: 1, offset: 1 << 33, limit: 200 },
            Request::Forget,
            Request::Status,
            Request::Unreadable { mount: r"C:\".into() },
        ]
    }

    fn replies() -> Vec<Reply> {
        let drive =
            |state| Drive { mount: r"D:\".into(), label: "Daten".into(), file_system: "NTFS".into(), state, entries: 5, unreadable: 1 };
        let states = [
            State::Starting,
            State::Scanning(None),
            State::Scanning(Some(100)),
            State::CatchingUp,
            State::Current,
            State::Trouble("x".into()),
        ];
        vec![
            Reply::Hello { version: 1 },
            Reply::Found(found()),
            Reply::Listed { list: 3, offset: 1 << 35, found: found(), lines: [None, Some(1 << 40)] },
            Reply::Page { list: 3, offset: 9, items: found().items.into_iter().map(Some).chain([None]).collect() },
            Reply::Outdated { list: 4 },
            Reply::Done,
            Reply::Status { changes: 1 << 50, drives: states.map(drive).into() },
            Reply::Unreadable(vec![("a".into(), "b".into())]),
            Reply::Refused("no".into()),
        ]
    }

    #[test]
    fn messages_arrive_as_they_were_sent() {
        for request in requests() {
            assert_eq!(Request::decode(&request.encode()[4..]), Ok(request));
        }
        for reply in replies() {
            assert_eq!(Reply::decode(&reply.encode()[4..]), Ok(reply));
        }
    }

    #[test]
    fn damaged_messages_are_refused_without_harm() {
        let all: Vec<Vec<u8>> = requests().iter().map(Request::encode).chain(replies().iter().map(Reply::encode)).collect();
        for message in &all {
            for end in 4..message.len() {
                let (request, reply) = (Request::decode(&message[4..end]), Reply::decode(&message[4..end]));
                // A shorter message can only make sense as one of the other kind.
                assert!(request.is_err() || reply.is_err());
            }
            for at in 4..message.len() {
                for value in [0, 1, 0x7F, 0x80, 0xFF] {
                    let mut message = message.clone();
                    message[at] = value;
                    let _ = (Request::decode(&message[4..]), Reply::decode(&message[4..]));
                }
            }
            assert!(Request::decode(&[&message[4..], &[0]].concat()).is_err());
        }
        // Lists that claim to be enormous.
        assert!(Reply::decode(&[7, 0xFF, 0xFF, 0xFF, 0xFF]).is_err());
        assert!(Request::decode(&[6, 0xFF, 0xFF, 0xFF, 0xFF, b'C']).is_err());
    }

    #[test]
    fn messages_are_put_together_from_pieces() {
        let bytes: Vec<u8> = requests().iter().flat_map(Request::encode).collect();
        let mut at = 0;
        let mut read = |buffer: &mut [u8]| {
            let count = buffer.len().min(3).min(bytes.len() - at);
            buffer[..count].copy_from_slice(&bytes[at..at + count]);
            at += count;
            Ok(count)
        };
        let mut got = Vec::new();
        while let Some(message) = receive(&mut read, 1000).unwrap() {
            got.push(Request::decode(&message).unwrap());
        }
        assert_eq!(got, requests());
        let from = |bytes: &'static [u8]| {
            let mut left = bytes;
            receive(move |buffer| io::Read::read(&mut left, buffer), 10).map_err(|error| error.kind())
        };
        assert_eq!(from(&[5, 0]), Err(ErrorKind::UnexpectedEof));
        assert_eq!(from(&[5, 0, 0, 0, 1]), Err(ErrorKind::UnexpectedEof));
        assert_eq!(from(&[11, 0, 0, 0]), Err(ErrorKind::InvalidData));
        assert_eq!(from(&[]), Ok(None));
    }
}
