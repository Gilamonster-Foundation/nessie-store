//! Integration tests: a real server on loopback, driven by a real SSH and
//! SFTP client.

mod access;
mod bind;
mod github;
mod harness;
mod key_cache;
mod refusals;
mod restart;
mod sharing;
mod stock_sftp;
mod tree;
