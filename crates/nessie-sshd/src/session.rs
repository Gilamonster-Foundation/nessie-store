//! One SSH connection: the login, and the refusal of everything but SFTP and
//! the commands of a client with its own copy.

use crate::commands;
use crate::login::{self, Logins, Refusal};
use crate::mounts::Mounts;
use crate::sftp::Sftp;
use russh::keys::PublicKey;
use russh::keys::ssh_key::public::KeyData;
use russh::server::{
    Auth, ChannelOpenHandle, Handler, Msg, PublicKeyOffer, Response, Session, VerifiedPublicKey,
};
use russh::{Channel, ChannelId, ChannelOpenFailure, Pty};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::mpsc;
use tokio::task::spawn_blocking;
use tracing::{error, info};

/// What every connection of a server shares.
pub(crate) struct Shared {
    pub(crate) logins: Logins,
    pub(crate) mounts: Arc<Mounts>,
    pub(crate) started: SystemTime,
}

/// The handler of one connection.
pub(crate) struct Connection {
    shared: Arc<Shared>,
    peer: Option<SocketAddr>,
    /// The login and key the last accepted offer named. A signed request is
    /// accepted only for exactly that pair.
    offered: Option<(String, KeyData)>,
    /// Set once the login is authenticated.
    login: Option<String>,
    /// Session channels that have not asked for anything yet.
    channels: HashMap<ChannelId, Channel<Msg>>,
    /// Channels a command runs on. It closes its channel when it is done.
    commands: HashSet<ChannelId>,
    /// Dropped with the connection. Shutdown waits for that.
    alive: mpsc::Sender<()>,
}

impl Connection {
    pub(crate) fn new(
        shared: Arc<Shared>,
        peer: Option<SocketAddr>,
        alive: mpsc::Sender<()>,
    ) -> Self {
        Self {
            shared,
            peer,
            offered: None,
            login: None,
            channels: HashMap::new(),
            commands: HashSet::new(),
            alive,
        }
    }

    fn refuse(&self, login: &str, why: impl std::fmt::Display) -> Auth {
        // The name is whatever the client sent, of any length. Only one that
        // could be a login is worth a line in the log.
        let login = if login::is_valid(login) {
            login
        } else {
            "(not a login name)"
        };
        info!(login, peer = ?self.peer, "login refused: {why}");
        Auth::reject()
    }

    /// Answer a channel request with a failure. A client that hears nothing
    /// waits forever.
    fn no(
        &self,
        what: &str,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        info!(login = ?self.login, peer = ?self.peer, "refused: {what}");
        session.channel_failure(channel)
    }

    async fn no_channel(&self, what: &str, reply: ChannelOpenHandle) {
        info!(login = ?self.login, peer = ?self.peer, "refused: {what}");
        reply
            .reject(ChannelOpenFailure::AdministrativelyProhibited)
            .await;
    }
}

impl Handler for Connection {
    type Error = russh::Error;

    // Only the public-key method is offered. A client that tries another one
    // anyway is refused here, so the refusal is logged.

    async fn auth_none(&mut self, user: &str) -> Result<Auth, russh::Error> {
        Ok(self.refuse(user, "no credentials were sent"))
    }

    async fn auth_password(&mut self, user: &str, _password: &str) -> Result<Auth, russh::Error> {
        Ok(self.refuse(user, "passwords are not accepted"))
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        user: &str,
        _submethods: &str,
        _response: Option<Response<'a>>,
    ) -> Result<Auth, russh::Error> {
        Ok(self.refuse(user, "keyboard-interactive is not accepted"))
    }

    /// The whole decision is made here, before the client has signed
    /// anything: a client then signs only with a key that will be accepted.
    /// russh calls this for every key, probed or not, before
    /// [`Handler::auth_publickey`].
    async fn auth_publickey_offered(
        &mut self,
        user: &str,
        offer: PublicKeyOffer<'_>,
    ) -> Result<Auth, russh::Error> {
        self.offered = None;
        let (shared, login, key) = (
            self.shared.clone(),
            user.to_owned(),
            offer.public_key.clone(),
        );
        let checked: Result<(), Refusal> =
            match spawn_blocking(move || shared.logins.check(&login, &key)).await {
                Ok(checked) => checked,
                Err(e) => {
                    error!(error = %e, "the login check panicked");
                    return Ok(Auth::reject());
                }
            };
        match checked {
            Ok(()) => {
                self.offered = Some((user.to_owned(), offer.public_key.key_data().clone()));
                Ok(Auth::Accept)
            }
            Err(why) => {
                let key = login::fingerprint(offer.public_key);
                Ok(self.refuse(user, format_args!("{why} ({key})")))
            }
        }
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, russh::Error> {
        let key: &PublicKey = key.public_key;
        let checked = self
            .offered
            .as_ref()
            .is_some_and(|(login, data)| login == user && data == key.key_data());
        if !checked {
            return Ok(self.refuse(user, "the signed key is not the one that was offered"));
        }
        info!(
            login = user, peer = ?self.peer, key = %login::fingerprint(key),
            "login accepted"
        );
        self.login = Some(user.to_owned());
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), russh::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn channel_open_x11(
        &mut self,
        _channel: Channel<Msg>,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), russh::Error> {
        self.no_channel("an x11 channel", reply).await;
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        _channel: Channel<Msg>,
        _host_to_connect: &str,
        _port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), russh::Error> {
        self.no_channel("a direct-tcpip channel", reply).await;
        Ok(())
    }

    async fn channel_open_forwarded_tcpip(
        &mut self,
        _channel: Channel<Msg>,
        _host_to_connect: &str,
        _port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), russh::Error> {
        self.no_channel("a forwarded-tcpip channel", reply).await;
        Ok(())
    }

    async fn channel_open_direct_streamlocal(
        &mut self,
        _channel: Channel<Msg>,
        _socket_path: &str,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), russh::Error> {
        self.no_channel("a direct-streamlocal channel", reply).await;
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), russh::Error> {
        self.channels.remove(&channel);
        self.commands.remove(&channel);
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        // The end of a command's input is not the end of its answer.
        if self.commands.contains(&channel) {
            return Ok(());
        }
        session.close(channel)
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        self.no("a pty", channel, session)
    }

    async fn x11_request(
        &mut self,
        channel: ChannelId,
        _single_connection: bool,
        _x11_auth_protocol: &str,
        _x11_auth_cookie: &str,
        _x11_screen_number: u32,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        self.no("x11 forwarding", channel, session)
    }

    async fn env_request(
        &mut self,
        channel: ChannelId,
        _variable_name: &str,
        _variable_value: &str,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        self.no("an environment variable", channel, session)
    }

    // A refused shell or command also closes the channel: `ssh` waits on an
    // open channel even after it was told no.

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        self.no("a shell", channel, session)?;
        session.close(channel)
    }

    async fn exec_request(
        &mut self,
        id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        let line = std::str::from_utf8(data)
            .ok()
            .filter(|line| line.starts_with(commands::PREFIX));
        let (Some(line), Some(login)) = (line, self.login.clone()) else {
            self.no("a command", id, session)?;
            return session.close(id);
        };
        let Some(channel) = self.channels.remove(&id) else {
            return self.no("a second request on one channel", id, session);
        };
        session.channel_success(id)?;
        self.commands.insert(id);
        tokio::spawn(commands::run(
            line.to_owned(),
            login,
            self.shared.mounts.clone(),
            channel,
            self.alive.clone(),
        ));
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        if name != "sftp" {
            return self.no("a subsystem that is not sftp", channel_id, session);
        }
        let (Some(channel), Some(login)) = (self.channels.remove(&channel_id), self.login.clone())
        else {
            return self.no("a second subsystem on one channel", channel_id, session);
        };
        session.channel_success(channel_id)?;
        let sftp = Sftp::new(
            login,
            self.shared.mounts.clone(),
            self.shared.started,
            self.alive.clone(),
        );
        russh_sftp::server::run(channel.into_stream(), sftp).await;
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        self.no("a window change", channel, session)
    }

    // Agent forwarding and the port and socket forwards (`tcpip-forward`,
    // `streamlocal-forward`) keep russh's defaults: they return `false`, and
    // russh answers each with a failure.
}
