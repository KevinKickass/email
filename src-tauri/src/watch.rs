//! One persistent, dedicated IDLE connection for the displayed folder.
use crate::{mail, Result};
use serde::Serialize;
use std::{
    net::{Shutdown, TcpStream},
    sync::mpsc,
    time::Duration,
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Update {
    changed: bool,
    connected: Option<bool>,
    retry_after_ms: u64,
}
impl Update {
    pub fn pending() -> Self {
        Self {
            changed: false,
            connected: None,
            retry_after_ms: 1000,
        }
    }
}
#[derive(Default)]
pub(crate) struct Watcher {
    connection: Option<(String, String, mail::Session, TcpStream)>,
}
impl Watcher {
    pub fn wait(&mut self, credentials: &mail::Credentials, folder: &str) -> Result<Update> {
        let account = credentials.account.identity();
        if self
            .connection
            .as_ref()
            .is_some_and(|(a, f, _, _)| a != &account || f != folder)
        {
            self.connection = None;
        }
        if self.connection.is_none() {
            let (mut session, socket) = mail::connect_watch(credentials)?;
            if !prepare(&mut session, folder)? {
                // A server without IDLE is checked once per minute.
                return Ok(Update {
                    changed: true,
                    connected: Some(true),
                    retry_after_ms: 60_000,
                });
            }
            self.connection = Some((account, folder.into(), session, socket));
            // Close the race between the initial fetch and EXAMINE, also on reconnect.
            return Ok(Update {
                changed: true,
                connected: Some(true),
                retry_after_ms: 250,
            });
        }
        let (_, _, session, socket) = self.connection.as_mut().unwrap();
        let result = wait_idle(session, socket, Duration::from_secs(30));
        match result {
            Ok(changed) => Ok(Update {
                changed,
                connected: Some(true),
                retry_after_ms: 250,
            }),
            Err(error) => {
                self.connection = None;
                Err(error)
            }
        }
    }
}

fn prepare<T: std::io::Read + std::io::Write>(
    session: &mut imap::Session<T>,
    folder: &str,
) -> Result<bool> {
    if !session
        .capabilities()
        .map_err(|e| e.to_string())?
        .has_str("IDLE")
    {
        return Ok(false);
    }
    session.examine(folder).map_err(|e| e.to_string())?;
    Ok(true)
}

fn wait_idle<T: std::io::Read + std::io::Write + imap::extensions::idle::SetReadTimeout>(
    session: &mut imap::Session<T>,
    socket: &TcpStream,
    timeout: Duration,
) -> Result<bool> {
    wait_idle_deadline(session, socket, timeout, timeout + Duration::from_secs(15))
}

fn wait_idle_deadline<
    T: std::io::Read + std::io::Write + imap::extensions::idle::SetReadTimeout,
>(
    session: &mut imap::Session<T>,
    socket: &TcpStream,
    timeout: Duration,
    deadline: Duration,
) -> Result<bool> {
    // imap 2.x clears the socket timeout before sending DONE. Bound the whole
    // exchange as well, so a broken server cannot strand the blocking worker.
    let watchdog_socket = socket.try_clone().map_err(|e| e.to_string())?;
    let (done, stopped) = mpsc::channel();
    let watchdog = std::thread::spawn(move || {
        if stopped.recv_timeout(deadline).is_err() {
            let _ = watchdog_socket.shutdown(Shutdown::Both);
            true
        } else {
            false
        }
    });
    let result = session
        .idle()
        .and_then(|idle| idle.wait_with_timeout(timeout));
    let _ = done.send(());
    if watchdog.join().unwrap_or(true) {
        return Err("IMAP-IDLE-Zeitlimit überschritten.".into());
    }
    result
        .map(|outcome| outcome == imap::extensions::idle::WaitOutcome::MailboxChanged)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};

    fn exchange(updates: Vec<Option<&'static str>>, timeout: Duration) -> Vec<Result<bool>> {
        let count = updates.len();
        let hang = updates.contains(&Some("hang"));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let tag = line.split_whitespace().next().unwrap();
            reader
                .get_mut()
                .write_all(format!("{tag} OK logged in\r\n").as_bytes())
                .unwrap();
            for update in updates {
                line.clear();
                reader.read_line(&mut line).unwrap();
                let (tag, command) = line.trim_end().split_once(' ').unwrap();
                assert_eq!(command, "IDLE");
                let tag = tag.to_string();
                reader.get_mut().write_all(b"+ idling\r\n").unwrap();
                if update == Some("disconnect") {
                    return;
                }
                if let Some(update) = update {
                    let notification = if update == "hang" {
                        "* 2 EXISTS\r\n"
                    } else {
                        update
                    };
                    reader.get_mut().write_all(notification.as_bytes()).unwrap();
                }
                line.clear();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line, "DONE\r\n");
                if update == Some("hang") {
                    line.clear();
                    assert_eq!(reader.read_line(&mut line).unwrap(), 0);
                    return;
                }
                reader
                    .get_mut()
                    .write_all(format!("{tag} OK idle completed\r\n").as_bytes())
                    .unwrap();
            }
        });
        let socket = TcpStream::connect(address).unwrap();
        let control = socket.try_clone().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut session = imap::Client::new(socket).login("user", "pass").unwrap();
        let results = (0..count)
            .map(|_| {
                if hang {
                    wait_idle_deadline(&mut session, &control, timeout, Duration::from_millis(500))
                } else {
                    wait_idle(&mut session, &control, timeout)
                }
            })
            .collect();
        drop(session);
        server.join().unwrap();
        results
    }

    #[test]
    fn capability_check_selects_readonly_and_never_idles_without_support() {
        let (mut session, server) = crate::folders::tests::fixture(vec![
            (
                "CAPABILITY".into(),
                "* CAPABILITY IMAP4rev1 IDLE\r\n".into(),
            ),
            (
                "EXAMINE \"INBOX\"".into(),
                "* 0 EXISTS\r\n* OK [UIDVALIDITY 7] valid\r\n".into(),
            ),
        ]);
        assert!(prepare(&mut session, "INBOX").unwrap());
        drop(session);
        server.join().unwrap();
        let (mut session, server) = crate::folders::tests::fixture(vec![(
            "CAPABILITY".into(),
            "* CAPABILITY IMAP4rev1\r\n".into(),
        )]);
        assert!(!prepare(&mut session, "INBOX").unwrap());
        drop(session);
        server.join().unwrap();
    }
    #[test]
    fn receives_new_mail_flags_and_deletions_on_the_same_connection() {
        let results = exchange(
            vec![
                Some("* 2 EXISTS\r\n"),
                Some("* 1 FETCH (FLAGS (\\Seen))\r\n"),
                Some("* 1 EXPUNGE\r\n"),
            ],
            Duration::from_secs(1),
        );
        assert!(results.into_iter().all(|result| result.unwrap()));
    }
    #[test]
    fn idle_timeout_sends_done_without_reporting_a_change() {
        let results = exchange(vec![None], Duration::from_millis(40));
        assert!(!results.into_iter().next().unwrap().unwrap());
    }
    #[test]
    fn a_server_that_never_completes_done_is_disconnected_and_retried() {
        let results = exchange(vec![Some("hang")], Duration::from_millis(40));
        assert!(results.into_iter().next().unwrap().is_err());
    }
    #[test]
    fn dropped_connection_is_an_error_for_reconnect() {
        let results = exchange(vec![Some("disconnect")], Duration::from_millis(40));
        assert!(results.into_iter().next().unwrap().is_err());
    }
}
