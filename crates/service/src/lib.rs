//! The parts of the RustySeek service: which files there are ([`live`], [`made_up`]), what a user may see of
//! them ([`viewer`]), and the answers to one program ([`talk`]). The program itself only adds the pipe.
#![forbid(unsafe_code)]

pub mod live;
pub mod made_up;
pub mod talk;
pub mod viewer;
