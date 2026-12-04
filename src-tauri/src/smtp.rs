//! Server-owned outgoing message size limits, on the connection used for delivery.
use crate::{
    mail::{Credentials, Security},
    Result,
};
use lettre::transport::smtp::{
    authentication::DEFAULT_MECHANISMS, client::SmtpConnection, client::TlsParameters,
    commands::Ehlo, extension::ClientId,
};
use std::time::Duration;

pub(crate) fn prepare(credentials: &Credentials, size: usize) -> Result<SmtpConnection> {
    let account = &credentials.account;
    let hello = ClientId::default();
    let tls = TlsParameters::new(account.smtp_host.clone()).map_err(|e| e.to_string())?;
    let mut connection = SmtpConnection::connect(
        (account.smtp_host.as_str(), account.smtp_port),
        Some(Duration::from_secs(15)),
        &hello,
        if matches!(account.smtp_security, Security::Tls) {
            Some(&tls)
        } else {
            None
        },
        None,
    )
    .map_err(|e| format!("SMTP-Verbindung fehlgeschlagen: {e}"))?;
    if matches!(account.smtp_security, Security::Starttls) {
        // Mandatory TLS; never authenticate if upgrading fails or is unsupported.
        connection
            .starttls(&tls, &hello)
            .map_err(|e| format!("SMTP-STARTTLS fehlgeschlagen: {e}"))?;
    }
    connection
        .auth(DEFAULT_MECHANISMS, &credentials.smtp_auth())
        .map_err(|e| format!("SMTP-Anmeldung fehlgeschlagen: {e}"))?;
    check_connection_size(&mut connection, &hello, size)?;
    Ok(connection)
}

fn check_connection_size(
    connection: &mut SmtpConnection,
    hello: &ClientId,
    size: usize,
) -> Result<()> {
    let response = connection
        .command(Ehlo::new(hello.clone()))
        .map_err(|e| e.to_string())?;
    check_size(response.message(), size)
}

fn check_size<'a>(lines: impl Iterator<Item = &'a str>, size: usize) -> Result<()> {
    for line in lines {
        let mut fields = line.split_whitespace();
        if fields
            .next()
            .is_some_and(|field| field.eq_ignore_ascii_case("SIZE"))
        {
            // SIZE without a number, or SIZE 0, advertises no fixed maximum.
            if let Some(limit) = fields
                .next()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|limit| *limit > 0)
            {
                if size as u64 > limit {
                    return Err(format!("Der SMTP-Server erlaubt maximal {limit} Bytes pro Nachricht; die vollständige Nachricht hat {size} Bytes."));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    #[test]
    fn uses_advertised_limits_without_inventing_a_client_maximum() {
        for (capability, size, allowed) in [
            ("SIZE 100", 100, true),
            ("SIZE 100", 101, false),
            ("size 104857600", 30 * 1024 * 1024, true),
            ("SIZE", usize::MAX, true),
            ("SIZE 0", usize::MAX, true),
            ("8BITMIME", usize::MAX, true),
            ("SIZE nonsense", usize::MAX, true),
        ] {
            assert_eq!(
                check_size([capability].into_iter(), size).is_ok(),
                allowed,
                "{capability}"
            );
        }
    }

    #[test]
    fn smtp_preflight_refuses_oversized_mail_before_mail_from_or_data() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(socket);
            reader
                .get_mut()
                .write_all(b"220 localhost ready\r\n")
                .unwrap();
            for _ in 0..2 {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with("EHLO "));
                reader
                    .get_mut()
                    .write_all(b"250-localhost\r\n250 SIZE 100\r\n")
                    .unwrap();
            }
            let mut line = String::new();
            assert_eq!(
                reader.read_line(&mut line).unwrap(),
                0,
                "unexpected submission: {line}"
            );
        });
        let hello = ClientId::default();
        let mut connection =
            SmtpConnection::connect(address, Some(Duration::from_secs(3)), &hello, None, None)
                .unwrap();
        let error = check_connection_size(&mut connection, &hello, 101).unwrap_err();
        assert!(error.contains("100 Bytes"));
        drop(connection);
        server.join().unwrap();
    }
}
