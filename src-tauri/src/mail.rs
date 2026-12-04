use crate::Result;
use lettre::{
    message::{header::ContentType, Attachment, Mailbox, MultiPart, SinglePart},
    transport::smtp::authentication::Credentials as SmtpCredentials,
    Message, SmtpTransport,
};
use mailparse::MailHeaderMap;
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    net::{TcpStream, ToSocketAddrs},
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const MAX_MESSAGE: u32 = 25 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub name: String,
    pub email: String,
    pub username: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_security: Security,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: Security,
    pub smtp_username: String,
    pub caldav_url: String,
    pub remember_password: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Security {
    Tls,
    Starttls,
}

impl Account {
    pub fn validate(&self) -> Result<()> {
        self.email
            .parse::<Mailbox>()
            .map_err(|_| "Bitte geben Sie eine gültige E-Mail-Adresse ein.")?;
        for host in [&self.imap_host, &self.smtp_host] {
            if host.is_empty()
                || host.len() > 253
                || host
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || "/@?#".contains(c))
            {
                return Err(
                    "Server bitte als Hostnamen oder IP-Adresse eingeben, ohne URL oder Pfad."
                        .into(),
                );
            }
        }
        if self.imap_port == 0 || self.smtp_port == 0 {
            return Err("Der Port muss zwischen 1 und 65535 liegen.".into());
        }
        if self.username.is_empty() || self.smtp_username.is_empty() {
            return Err("Ein Benutzername ist erforderlich.".into());
        }
        Ok(())
    }
    pub fn identity(&self) -> String {
        serde_json::to_string(&(&self.imap_host, self.imap_port, &self.username)).unwrap()
    }
    fn secret_key(&self, smtp: bool) -> String {
        if smtp {
            serde_json::to_string(&("smtp", &self.smtp_host, self.smtp_port, &self.smtp_username))
                .unwrap()
        } else {
            format!("imap:{}", self.identity())
        }
    }
}

// Intentionally neither Debug nor Serialize: secrets never go into logs, IPC responses or redb.
#[derive(Clone)]
pub struct Credentials {
    pub account: Account,
    password: String,
    smtp_password: String,
}
impl Credentials {
    pub(crate) fn smtp_auth(&self) -> SmtpCredentials {
        SmtpCredentials::new(
            self.account.smtp_username.clone(),
            self.smtp_password.clone(),
        )
    }

    pub fn resolve(
        account: Account,
        mut password: String,
        mut smtp_password: String,
    ) -> Result<Self> {
        if password.is_empty() {
            password = Self::entry(&account, false)?.get_password().map_err(|_| {
                "Kein gespeichertes IMAP-Kennwort verfügbar. Bitte Kennwort eingeben."
            })?;
        }
        if smtp_password.is_empty() {
            smtp_password = Self::entry(&account, true)
                .and_then(|entry| entry.get_password().map_err(|_| String::new()))
                .unwrap_or_else(|_| password.clone());
        }
        Ok(Self {
            account,
            password,
            smtp_password,
        })
    }
    fn entry(a: &Account, smtp: bool) -> Result<keyring::Entry> {
        keyring::Entry::new("de.email.desktop", &a.secret_key(smtp))
            .map_err(|_| "Der Betriebssystem-Schlüsselspeicher ist nicht verfügbar.".into())
    }
    pub fn persist(&self) -> Result<()> {
        // Session-only mode must also work on desktops without a Secret Service.
        // It does not erase previously saved credentials; the UI states that explicitly.
        if !self.account.remember_password {
            return Ok(());
        }
        for (smtp, password) in [(false, &self.password), (true, &self.smtp_password)] {
            let entry = Self::entry(&self.account, smtp)?;
            entry.set_password(password).map_err(|_| "Kennwort konnte nicht im Schlüsselspeicher gespeichert werden. Entsperren Sie ihn oder deaktivieren Sie „Kennwort merken“.")?;
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Folder {
    pub name: String,
    pub label: String,
    pub selectable: bool,
    #[serde(default)]
    pub role: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mail {
    pub uid: u32,
    pub from: String,
    pub reply_to: String,
    #[serde(default)]
    pub cc: Option<String>,
    pub to: String,
    pub subject: String,
    pub date: String,
    pub unread: bool,
    pub flagged: bool,
    #[serde(default)]
    pub tags: Vec<u8>,
    pub size: u32,
    pub body: Option<String>,
    #[serde(default)]
    pub html: Option<String>,
    #[serde(default)]
    pub html_warning: Option<String>,
    #[serde(default)]
    pub links: Vec<String>,
    #[serde(default)]
    pub remote_images: Vec<String>,
    #[serde(default)]
    pub body_version: u8,
    pub attachments: Vec<String>,
    #[serde(default)]
    pub attachment_sizes: Vec<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub messages: Vec<Mail>,
    pub uid_validity: u32,
    pub offline: bool,
    pub warning: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Draft {
    #[serde(default = "new_id")]
    pub id: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub attachments: Vec<crate::attachments::AttachmentRef>,
    #[serde(default)]
    pub sent_folder: Option<String>,
    pub to: String,
    pub subject: String,
    pub body: String,
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub(crate) type Session = imap::Session<native_tls::TlsStream<TcpStream>>;
pub(crate) fn connect(c: &Credentials) -> Result<Session> {
    connect_watch(c).map(|(session, _)| session)
}

pub(crate) fn connect_watch(c: &Credentials) -> Result<(Session, TcpStream)> {
    let a = &c.account;
    // DNS resolution may take longer than the per-socket timeout. Runs on a blocking worker.
    let addresses = (a.imap_host.as_str(), a.imap_port)
        .to_socket_addrs()
        .map_err(|_| "IMAP-Servername konnte nicht aufgelöst werden.")?;
    let mut stream = None;
    for addr in addresses.take(4) {
        if let Ok(s) = TcpStream::connect_timeout(&addr, TIMEOUT) {
            stream = Some(s);
            break;
        }
    }
    let stream =
        stream.ok_or("IMAP-Server ist nicht erreichbar. Server, Port und Netzwerk prüfen.")?;
    stream
        .set_read_timeout(Some(TIMEOUT))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(TIMEOUT))
        .map_err(|e| e.to_string())?;
    let socket = stream.try_clone().map_err(|e| e.to_string())?;
    let tls =
        native_tls::TlsConnector::new().map_err(|_| "TLS konnte nicht initialisiert werden.")?;
    let client = match a.imap_security {
        Security::Tls => {
            let stream = tls.connect(&a.imap_host, stream).map_err(|_| {
                "IMAP-TLS-Verbindung fehlgeschlagen. Zertifikat und Servername prüfen."
            })?;
            let mut client = imap::Client::new(stream);
            client
                .read_greeting()
                .map_err(|_| "IMAP-Server antwortet nicht korrekt.")?;
            client
        }
        Security::Starttls => {
            let mut client = imap::Client::new(stream);
            client
                .read_greeting()
                .map_err(|_| "IMAP-Server antwortet nicht korrekt.")?;
            client.secure(&a.imap_host, &tls).map_err(|_| "IMAP-STARTTLS fehlgeschlagen. Es werden keine Zugangsdaten unverschlüsselt gesendet.")?
        }
    };
    let session = client.login(&a.username, &c.password).map_err(|_| {
        "IMAP-Anmeldung fehlgeschlagen. Benutzername, Kennwort oder App-Passwort prüfen."
            .to_string()
    })?;
    Ok((session, socket))
}

pub fn folders(c: &Credentials) -> Result<Vec<Folder>> {
    let mut session = connect(c)?;
    let names = session
        .list(Some(""), Some("*"))
        .map_err(|_| "IMAP-Ordner konnten nicht abgerufen werden.")?;
    let mut result: Vec<Folder> = names
        .iter()
        .map(|n| Folder {
            name: n.name().into(),
            label: crate::folders::decode_name(n.name()),
            role: crate::folders::role(n.name(), n.attributes()),
            selectable: !n
                .attributes()
                .iter()
                .any(|a| matches!(a, imap::types::NameAttribute::NoSelect)),
        })
        .collect();
    result.sort_by_key(|f| (!f.name.eq_ignore_ascii_case("INBOX"), f.name.clone()));
    let _ = session.logout();
    Ok(result)
}

pub(crate) fn validate_folder(folder: &str) -> Result<()> {
    if folder.is_empty() || folder.chars().any(char::is_control) {
        Err("Ungültiger Ordnername.".into())
    } else {
        Ok(())
    }
}

fn parse_header(raw: &[u8], uid: u32, unread: bool, flagged: bool, size: u32) -> Result<Mail> {
    let (headers, _) = mailparse::parse_headers(raw)
        .map_err(|_| "Nachrichtenkopf konnte nicht gelesen werden.")?;
    let get = |name: &str| headers.get_first_value(name).unwrap_or_default();
    Ok(Mail {
        uid,
        from: get("From"),
        reply_to: get("Reply-To"),
        to: get("To"),
        cc: Some(get("Cc")),
        subject: {
            let s = get("Subject");
            if s.is_empty() {
                "(Kein Betreff)".into()
            } else {
                s
            }
        },
        date: get("Date"),
        unread,
        flagged,
        tags: vec![],
        size,
        body: None,
        html: None,
        html_warning: None,
        links: vec![],
        remote_images: vec![],
        body_version: 0,
        attachments: vec![],
        attachment_sizes: vec![],
    })
}

pub fn list(c: &Credentials, folder: &str) -> Result<Snapshot> {
    validate_folder(folder)?;
    let mut session = connect(c)?;
    let mailbox = session
        .examine(folder)
        .map_err(|_| "Ordner konnte nicht geöffnet werden.")?;
    let validity = mailbox
        .uid_validity
        .ok_or("Server liefert keine UIDVALIDITY; sicherer Cache ist nicht möglich.")?;
    let mut messages = Vec::new();
    if mailbox.exists > 0 {
        let range = format!(
            "{}:{}",
            mailbox.exists.saturating_sub(99).max(1),
            mailbox.exists
        );
        let data = session
            .fetch(
                range,
                "(UID FLAGS RFC822.SIZE BODY.PEEK[HEADER.FIELDS (FROM REPLY-TO TO CC SUBJECT DATE)])",
            )
            .map_err(|_| "Nachrichtenliste konnte nicht abgerufen werden.")?;
        for fetch in data.iter() {
            if let (Some(uid), Some(header)) = (fetch.uid, fetch.header()) {
                let mut message = parse_header(
                    header,
                    uid,
                    !fetch
                        .flags()
                        .iter()
                        .any(|f| matches!(f, imap::types::Flag::Seen)),
                    fetch
                        .flags()
                        .iter()
                        .any(|f| matches!(f, imap::types::Flag::Flagged)),
                    fetch.size.unwrap_or(0),
                )?;
                message.tags = tags_from_flags(fetch.flags());
                messages.push(message);
            }
        }
    }
    messages.sort_by_key(|m| std::cmp::Reverse(m.uid));
    let _ = session.logout();
    Ok(Snapshot {
        messages,
        uid_validity: validity,
        offline: false,
        warning: None,
    })
}

pub(crate) fn verify_validity(actual: Option<u32>, expected: u32, uid: u32) -> Result<()> {
    if uid == 0 || expected == 0 || actual != Some(expected) {
        Err("Der Ordner hat sich auf dem Server geändert. Bitte zuerst aktualisieren.".into())
    } else {
        Ok(())
    }
}

pub fn read(c: &Credentials, folder: &str, uid: u32, validity: u32) -> Result<(Mail, Vec<u8>)> {
    validate_folder(folder)?;
    let mut session = connect(c)?;
    let mailbox = session
        .examine(folder)
        .map_err(|_| "Ordner konnte nicht geöffnet werden.")?;
    verify_validity(mailbox.uid_validity, validity, uid)?;
    let metadata = session
        .uid_fetch(uid.to_string(), "(UID RFC822.SIZE)")
        .map_err(|_| "Nachricht nicht erreichbar.")?;
    let size = metadata
        .iter()
        .find(|f| f.uid == Some(uid))
        .and_then(|f| f.size)
        .ok_or("Nachricht wurde verschoben oder gelöscht.")?;
    if size > MAX_MESSAGE {
        return Err(
            "Diese Nachricht ist größer als 25 MiB und kann nicht vollständig geladen werden."
                .into(),
        );
    }
    let data = session
        .uid_fetch(
            uid.to_string(),
            format!("(UID FLAGS RFC822.SIZE BODY.PEEK[]<0.{MAX_MESSAGE}>)"),
        )
        .map_err(|_| "Nachricht konnte nicht abgerufen werden.")?;
    let fetch = data
        .iter()
        .find(|f| f.uid == Some(uid))
        .ok_or("Nachricht ist nicht mehr vorhanden.")?;
    let raw = fetch
        .body()
        .ok_or("Nachricht hat keinen lesbaren Inhalt.")?;
    let mut mail = parse_header(
        raw,
        uid,
        !fetch
            .flags()
            .iter()
            .any(|f| matches!(f, imap::types::Flag::Seen)),
        fetch
            .flags()
            .iter()
            .any(|f| matches!(f, imap::types::Flag::Flagged)),
        size,
    )?;
    populate_body(&mut mail, raw)?;
    mail.tags = tags_from_flags(fetch.flags());
    let _ = session.logout();
    Ok((mail, raw.to_vec()))
}

pub const BODY_VERSION: u8 = 2;

pub fn populate_body(mail: &mut Mail, raw: &[u8]) -> Result<()> {
    let (body, files) = decode_content(raw)?;
    let (headers, _) = mailparse::parse_headers(raw).map_err(|e| e.to_string())?;
    mail.cc = Some(headers.get_first_value("Cc").unwrap_or_default());
    mail.attachments = files.iter().map(|f| f.name.clone()).collect();
    mail.attachment_sizes = files.iter().map(|f| f.data.len() as u64).collect();
    mail.body = body.plain.filter(|text| !text.trim().is_empty());
    mail.html = None;
    mail.html_warning = body.warning;
    mail.links.clear();
    mail.remote_images.clear();
    if let Some(source) = body.html {
        match crate::html::render(&source) {
            Ok(rendered) => {
                if mail.body.is_none() {
                    mail.body = Some(rendered.text);
                }
                mail.html = Some(rendered.html);
                mail.links = rendered.links;
                mail.remote_images = rendered.remote_images;
            }
            Err(error) => mail.html_warning = Some(error),
        }
    }
    mail.body_version = BODY_VERSION;
    Ok(())
}

#[derive(Default)]
struct Body {
    plain: Option<String>,
    html: Option<String>,
    warning: Option<String>,
}

pub(crate) fn decode_parts(raw: &[u8]) -> Result<(Vec<String>, Vec<crate::attachments::Content>)> {
    let (body, files) = decode_content(raw)?;
    Ok((body.plain.into_iter().collect(), files))
}

fn decode_content(raw: &[u8]) -> Result<(Body, Vec<crate::attachments::Content>)> {
    if raw.len() > MAX_MESSAGE as usize {
        return Err(
            "Diese Nachricht ist größer als 25 MiB und kann nicht vollständig geladen werden."
                .into(),
        );
    }
    // Every multipart recursion in mailparse needs a Content-Type field. Bound
    // those before calling its recursive parser, including folded header values.
    let types = raw
        .split(|b| *b == b'\n')
        .filter(|line| {
            line.split(|b| *b == b':')
                .next()
                .unwrap_or_default()
                .trim_ascii()
                .eq_ignore_ascii_case(b"Content-Type")
        })
        .count();
    if types > 128 {
        return Err("Die MIME-Struktur der Nachricht ist zu komplex.".into());
    }
    let parsed =
        mailparse::parse_mail(raw).map_err(|_| "MIME-Nachricht konnte nicht gelesen werden.")?;
    let mut files = Vec::new();
    let body = collect_parts(&parsed, &mut files, 0)?;
    Ok((body, files))
}

fn collect_parts(
    part: &mailparse::ParsedMail<'_>,
    attachments: &mut Vec<crate::attachments::Content>,
    depth: usize,
) -> Result<Body> {
    if depth > 30 {
        return Err("Die MIME-Struktur der Nachricht ist zu tief verschachtelt.".into());
    }
    let disposition = part.get_content_disposition();
    let filename = disposition
        .params
        .get("filename")
        .or_else(|| part.ctype.params.get("name"));
    if disposition.disposition == mailparse::DispositionType::Attachment
        || filename.is_some()
        || (part.subparts.is_empty() && !part.ctype.mimetype.starts_with("text/"))
    {
        if attachments.len() >= crate::attachments::MAX_FILES {
            return Err("Maximal 50 Anhänge pro Nachricht.".into());
        }
        let data = part
            .get_body_raw()
            .map_err(|_| "Anhang konnte nicht dekodiert werden.")?;
        attachments.push(crate::attachments::Content {
            name: crate::attachments::safe_name(
                filename.map(String::as_str).unwrap_or("attachment.bin"),
            ),
            data,
        });
        return Ok(Body::default());
    }
    if matches!(part.ctype.mimetype.as_str(), "text/plain" | "text/html") {
        let text = match part.get_body() {
            Ok(text) => text,
            Err(_) if part.ctype.mimetype == "text/html" => return Ok(Body { warning: Some("HTML-Inhalt konnte nicht dekodiert werden. Nur-Text wird angezeigt, sofern vorhanden.".into()), ..Body::default() }),
            Err(_) => return Err("Zeichensatz der Nachricht konnte nicht gelesen werden.".into()),
        };
        return Ok(if part.ctype.mimetype == "text/html" {
            Body {
                plain: None,
                html: Some(text),
                warning: None,
            }
        } else {
            Body {
                plain: Some(text),
                html: None,
                warning: None,
            }
        });
    }
    let bodies = part
        .subparts
        .iter()
        .map(|child| collect_parts(child, attachments, depth + 1))
        .collect::<Result<Vec<_>>>()?;
    if part.ctype.mimetype == "multipart/alternative" {
        let mut selected = Body::default();
        for child in bodies {
            if child.warning.is_some() {
                selected.warning = child.warning;
            }
            if child.plain.is_some() {
                selected.plain = child.plain;
            }
            if child.html.is_some() {
                selected.html = child.html;
            }
        }
        if selected.html.is_some() {
            selected.warning = None;
        }
        return Ok(selected);
    }
    if part.ctype.mimetype == "multipart/related" {
        let root = part
            .ctype
            .params
            .get("start")
            .and_then(|id| {
                part.subparts.iter().position(|child| {
                    child.headers.get_first_value("Content-ID").as_deref() == Some(id.as_str())
                })
            })
            .unwrap_or(0);
        return Ok(bodies.into_iter().nth(root).unwrap_or_default());
    }
    let warning = bodies.iter().find_map(|body| body.warning.clone());
    let bodies: Vec<_> = bodies
        .into_iter()
        .filter(|body| body.plain.is_some() || body.html.is_some())
        .collect();
    let plain = if !bodies.is_empty() && bodies.iter().all(|body| body.plain.is_some()) {
        Some(
            bodies
                .iter()
                .filter_map(|body| body.plain.as_deref())
                .collect::<Vec<_>>()
                .join("\n\n"),
        )
    } else {
        None
    };
    let html = if bodies.iter().any(|body| body.html.is_some()) {
        Some(
            bodies
                .iter()
                .map(|body| {
                    body.html.clone().unwrap_or_else(|| {
                        format!(
                            "<pre>{}</pre>",
                            crate::html::escape(body.plain.as_deref().unwrap_or_default())
                        )
                    })
                })
                .collect::<Vec<_>>()
                .join("<hr>"),
        )
    } else {
        None
    };
    Ok(Body {
        plain,
        html,
        warning,
    })
}

pub(crate) fn tags_from_flags(flags: &[imap::types::Flag<'_>]) -> Vec<u8> {
    (1..=4)
        .filter(|tag| flags.iter().any(|flag| matches!(flag,
            imap::types::Flag::Custom(keyword) if keyword.eq_ignore_ascii_case(&format!("$label{tag}"))
        )))
        .collect()
}

fn tag_keywords(tag: u8, value: bool) -> Result<String> {
    match tag {
        0 if !value => Ok("$label1 $label2 $label3 $label4".into()),
        1..=4 => Ok(format!("$label{tag}")),
        _ => Err("Unbekannte Farbmarkierung.".into()),
    }
}

pub fn set_tag(
    c: &Credentials,
    folder: &str,
    uid: u32,
    validity: u32,
    tag: u8,
    value: bool,
) -> Result<Vec<u8>> {
    validate_folder(folder)?;
    tag_keywords(tag, value)?;
    let mut session = connect(c)?;
    let result = set_tag_on(&mut session, folder, uid, validity, tag, value);
    let _ = session.logout();
    result
}

fn set_tag_on<T: std::io::Read + std::io::Write>(
    session: &mut imap::Session<T>,
    folder: &str,
    uid: u32,
    validity: u32,
    tag: u8,
    value: bool,
) -> Result<Vec<u8>> {
    validate_folder(folder)?;
    let keywords = tag_keywords(tag, value)?;
    let mailbox = session
        .select(folder)
        .map_err(|_| "Ordner konnte nicht zum Schreiben geöffnet werden.")?;
    verify_validity(mailbox.uid_validity, validity, uid)?;
    if value && !mailbox.permanent_flags.iter().any(|flag|
        matches!(flag, imap::types::Flag::MayCreate) ||
        matches!(flag, imap::types::Flag::Custom(keyword) if keyword.eq_ignore_ascii_case(&keywords))) {
        return Err("Dieser Server unterstützt keine dauerhaften Farbmarkierungen.".into());
    }
    // Modify only our keywords; preserve Seen, Flagged and all other clients' tags.
    let data = session
        .uid_store(
            uid.to_string(),
            format!("{}FLAGS ({keywords})", if value { "+" } else { "-" }),
        )
        .map_err(|_| "Farbmarkierung konnte nicht gespeichert werden.")?;
    let fetch = data
        .iter()
        .find(|fetch| fetch.uid == Some(uid))
        .ok_or("Nachricht wurde verschoben oder gelöscht.")?;
    let tags = tags_from_flags(fetch.flags());
    if (tag == 0 && !tags.is_empty()) || (tag != 0 && tags.contains(&tag) != value) {
        return Err("Der Server hat die Farbmarkierung nicht übernommen.".into());
    }
    Ok(tags)
}

pub fn set_flag(
    c: &Credentials,
    folder: &str,
    uid: u32,
    validity: u32,
    kind: &str,
    value: bool,
) -> Result<()> {
    validate_folder(folder)?;
    let flag = match kind {
        "seen" => "\\Seen",
        "flagged" => "\\Flagged",
        _ => return Err("Unbekannte Markierung.".into()),
    };
    let mut session = connect(c)?;
    let mailbox = session
        .select(folder)
        .map_err(|_| "Ordner konnte nicht zum Schreiben geöffnet werden.")?;
    verify_validity(mailbox.uid_validity, validity, uid)?;
    session
        .uid_store(
            uid.to_string(),
            format!("{}FLAGS.SILENT ({flag})", if value { "+" } else { "-" }),
        )
        .map_err(|_| "Markierung konnte nicht gespeichert werden.")?;
    let _ = session.logout();
    Ok(())
}

pub(crate) fn smtp(c: &Credentials) -> Result<SmtpTransport> {
    let a = &c.account;
    let builder = match a.smtp_security {
        Security::Tls => SmtpTransport::relay(&a.smtp_host),
        Security::Starttls => SmtpTransport::starttls_relay(&a.smtp_host),
    }
    .map_err(|_| "SMTP-TLS-Konfiguration ist ungültig.")?;
    Ok(builder
        .port(a.smtp_port)
        .timeout(Some(TIMEOUT))
        .credentials(SmtpCredentials::new(
            a.smtp_username.clone(),
            c.smtp_password.clone(),
        ))
        .build())
}

pub fn test_smtp(c: &Credentials) -> Result<()> {
    match smtp(c)?.test_connection() {
        Ok(true) => Ok(()),
        _ => Err("SMTP-Verbindung oder Anmeldung fehlgeschlagen. Server, Port, TLS und Zugangsdaten prüfen. Es wurde keine Nachricht gesendet.".into()),
    }
}

pub(crate) fn build_message(
    a: &Account,
    draft: &Draft,
    attachments: &[crate::attachments::Content],
) -> Result<Message> {
    if draft.body.len() > 10 * 1024 * 1024 {
        return Err("Die Nachricht ist zu groß (maximal 10 MiB).".into());
    }
    if draft.subject.trim().is_empty() || draft.to.trim().is_empty() {
        return Err("Empfänger und Betreff sind erforderlich.".into());
    }
    let mut builder = Message::builder()
        .from(Mailbox::new(
            Some(a.name.clone()),
            a.email
                .parse()
                .map_err(|_| "Absenderadresse ist ungültig.")?,
        ))
        .subject(&draft.subject)
        .message_id(Some(format!("<{}@email.local>", draft.id)));
    for recipient in recipients(&draft.to)? {
        builder = builder.to(recipient);
    }
    if attachments.is_empty() {
        builder
            .header(ContentType::TEXT_PLAIN)
            .body(draft.body.clone())
    } else {
        let mut mixed = MultiPart::mixed().singlepart(SinglePart::plain(draft.body.clone()));
        for file in attachments {
            mixed = mixed.singlepart(Attachment::new(file.name.clone()).body(
                file.data.clone(),
                ContentType::parse("application/octet-stream").unwrap(),
            ));
        }
        builder.multipart(mixed)
    }
    .map_err(|_| "Nachricht konnte nicht erstellt werden.".into())
}

// Split only outside display names, comments and angle addresses. A colon after
// a group name starts an RFC address group; after an address it is a separator.
fn recipients(input: &str) -> Result<Vec<Mailbox>> {
    let mut entries = Vec::new();
    let mut token = String::new();
    let (mut quoted, mut escaped, mut angle, mut comment) = (false, false, false, 0u32);
    for ch in input.chars() {
        if escaped {
            token.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && (quoted || comment > 0) {
            escaped = true;
        } else if ch == '"' && comment == 0 {
            quoted = !quoted;
        } else if !quoted {
            match ch {
                '(' => comment += 1,
                ')' => comment = comment.saturating_sub(1),
                '<' if comment == 0 => angle = true,
                '>' if comment == 0 => angle = false,
                ',' | ';' | ':' if !angle && comment == 0 => {
                    if (ch != ':' || token.contains('@')) && !token.trim().is_empty() {
                        entries.push(token.trim().to_string());
                    }
                    token.clear();
                    continue;
                }
                _ => {}
            }
        }
        token.push(ch);
    }
    if !token.trim().is_empty() {
        entries.push(token.trim().to_string());
    }
    if quoted || angle || comment > 0 || escaped || entries.is_empty() {
        return Err("Eine Empfängeradresse ist ungültig.".into());
    }
    entries.into_iter().map(|entry| entry.parse::<Mailbox>().map_err(|_| "Eine Empfängeradresse ist ungültig. Mehrere Adressen mit Komma, Semikolon oder Doppelpunkt trennen.".into())).collect()
}

pub(crate) fn envelope(a: &Account, draft: &Draft) -> Result<lettre::address::Envelope> {
    let from = a
        .email
        .parse()
        .map_err(|_| "Absenderadresse ist ungültig.")?;
    let recipients = recipients(&draft.to)?
        .into_iter()
        .map(|m| m.email)
        .collect();
    lettre::address::Envelope::new(Some(from), recipients)
        .map_err(|_| "Empfänger und Betreff sind erforderlich.".into())
}

pub fn probe_caldav(url: &str) -> Result<String> {
    let mut url =
        reqwest::Url::parse(url).map_err(|_| "Bitte eine gültige HTTPS-Adresse eingeben.")?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return Err("CalDAV benötigt eine HTTPS-Adresse ohne eingebettete Zugangsdaten.".into());
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?;
    for _ in 0..5 {
        let response = client.request(reqwest::Method::from_bytes(b"PROPFIND").unwrap(), url.clone()).header("Depth", "0").header("Content-Type", "application/xml; charset=utf-8")
            .body("<?xml version=\"1.0\"?><d:propfind xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\"><d:prop><d:current-user-principal/><c:calendar-home-set/><d:resourcetype/></d:prop></d:propfind>")
            .send().map_err(|_| "CalDAV-Endpunkt nicht erreichbar oder TLS-Zertifikat ungültig.")?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get("Location")
                .and_then(|v| v.to_str().ok())
                .ok_or("Weiterleitung ohne gültige Zieladresse.")?;
            url = url
                .join(location)
                .map_err(|_| "Ungültige CalDAV-Weiterleitung.")?;
            if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
                return Err("Unsichere CalDAV-Weiterleitung wurde abgelehnt.".into());
            }
            continue;
        }
        if response.status() == 401 || response.status() == 403 {
            return Ok("Der HTTPS-Endpunkt verlangt eine Anmeldung. CalDAV-Unterstützung ist damit noch nicht bestätigt. Authentifizierte Kalendersynchronisation folgt.".into());
        }
        if response.status().as_u16() != 207 {
            return Err(format!("Keine CalDAV-Antwort (HTTP {}). Bitte den Kalender-Endpunkt beim Anbieter erfragen.", response.status().as_u16()));
        }
        let mut xml = String::new();
        response
            .take(512 * 1024)
            .read_to_string(&mut xml)
            .map_err(|_| "CalDAV-Antwort konnte nicht gelesen werden.")?;
        let doc = roxmltree::Document::parse(&xml)
            .map_err(|_| "CalDAV-Endpunkt liefert kein gültiges XML.")?;
        let supported = doc
            .descendants()
            .filter(|n| n.has_tag_name(("DAV:", "propstat")))
            .any(|propstat| {
                propstat.children().any(|n| {
                    n.has_tag_name(("DAV:", "status"))
                        && n.text()
                            .is_some_and(|s| s.split_whitespace().nth(1) == Some("200"))
                }) && propstat.descendants().any(|n| {
                    n.tag_name().namespace() == Some("urn:ietf:params:xml:ns:caldav")
                        && ["calendar", "calendar-home-set"].contains(&n.tag_name().name())
                })
            });
        return Ok(if supported { "CalDAV-Eigenschaften erkannt. Die Adresse kann gespeichert werden; Kalendersynchronisation folgt." } else { "WebDAV-Endpunkt erreichbar. CalDAV konnte ohne Anmeldung noch nicht bestätigt werden." }.into());
    }
    Err("Zu viele CalDAV-Weiterleitungen.".into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[test]
    fn recipient_separators_preserve_names_and_match_the_smtp_envelope() {
        for to in [
            "one@example.org; two@example.org: three@example.org,",
            "Team: one@example.org, two@example.org, three@example.org;",
            "\"Doe, Jane; Team: A\" <one@example.org>; two@example.org: three@example.org",
        ] {
            let mut draft = crate::outbox::tests::draft();
            draft.to = to.into();
            let message = build_message(&account(), &draft, &[]).unwrap();
            assert_eq!(message.envelope().to().len(), 3);
            assert_eq!(envelope(&account(), &draft).unwrap(), *message.envelope());
        }
        assert!(recipients("bad address; good@example.org").is_err());
        assert!(recipients("; : ;").is_err());
        assert!(recipients("\"Unclosed <a@example.org>").is_err());
    }
    #[test]
    fn cc_headers_are_loaded_and_recovered_from_cached_mime() {
        let raw = b"From: sender@example.org\r\nCc: copy@example.org\r\n\r\nText";
        let mut mail = parse_header(raw, 1, false, false, 0).unwrap();
        assert_eq!(mail.cc.as_deref(), Some("copy@example.org"));
        mail.cc = None;
        populate_body(&mut mail, raw).unwrap();
        assert_eq!(mail.cc.as_deref(), Some("copy@example.org"));
    }
    #[test]
    fn tags_are_sorted_case_insensitive_and_legacy_messages_default_to_untagged() {
        use imap::types::Flag;
        assert_eq!(
            tags_from_flags(&[
                Flag::Custom("$LABEL4".into()),
                Flag::Seen,
                Flag::Flagged,
                Flag::Custom("$label1".into()),
                Flag::Custom("$label5".into()),
                Flag::Custom("$label1".into()),
                Flag::Custom("project".into()),
            ]),
            vec![1, 4]
        );
        assert!(tag_keywords(5, true).is_err());
        assert!(tag_keywords(0, true).is_err());
        let original = parse_header(b"Subject: test\r\n\r\n", 9, true, false, 20).unwrap();
        let mut legacy = serde_json::to_value(original).unwrap();
        legacy.as_object_mut().unwrap().remove("tags");
        assert!(serde_json::from_value::<Mail>(legacy)
            .unwrap()
            .tags
            .is_empty());
    }

    #[test]
    fn tag_store_only_changes_requested_keywords_and_returns_server_flags() {
        let (mut session, server) = crate::folders::tests::fixture(vec![
            ("SELECT \"INBOX\"".into(), "* OK [UIDVALIDITY 4] stable\r\n* OK [PERMANENTFLAGS (\\Seen \\Flagged \\*)] flags\r\n".into()),
            ("UID STORE 9 +FLAGS ($label2)".into(), "* 1 FETCH (UID 9 FLAGS (\\Seen \\Flagged $label1 $label2 project))\r\n".into()),
            ("SELECT \"INBOX\"".into(), "* OK [UIDVALIDITY 4] stable\r\n".into()),
            ("UID STORE 9 -FLAGS ($label1 $label2 $label3 $label4)".into(), "* 1 FETCH (UID 9 FLAGS (\\Seen \\Flagged project))\r\n".into()),
        ]);
        assert_eq!(
            set_tag_on(&mut session, "INBOX", 9, 4, 2, true).unwrap(),
            vec![1, 2]
        );
        assert!(set_tag_on(&mut session, "INBOX", 9, 4, 0, false)
            .unwrap()
            .is_empty());
        drop(session);
        server.join().unwrap();
    }

    #[test]
    fn tag_store_rejects_uid_resets_and_servers_without_keyword_support() {
        for (validity, flags) in [(5, "\\*"), (4, "\\Seen \\Flagged")] {
            let (mut session, server) = crate::folders::tests::fixture(vec![
                ("SELECT \"INBOX\"".into(), format!("* OK [UIDVALIDITY {validity}] stable\r\n* OK [PERMANENTFLAGS ({flags})] flags\r\n")),
            ]);
            assert!(set_tag_on(&mut session, "INBOX", 9, 4, 1, true).is_err());
            drop(session);
            server.join().unwrap();
        }
    }

    #[test]
    fn tag_store_does_not_claim_success_for_missing_messages_or_ignored_keywords() {
        for response in ["", "* 1 FETCH (UID 9 FLAGS (\\Seen))\r\n"] {
            let (mut session, server) = crate::folders::tests::fixture(vec![
                (
                    "SELECT \"INBOX\"".into(),
                    "* OK [UIDVALIDITY 4] stable\r\n* OK [PERMANENTFLAGS (\\*)] flags\r\n".into(),
                ),
                ("UID STORE 9 +FLAGS ($label1)".into(), response.into()),
            ]);
            assert!(set_tag_on(&mut session, "INBOX", 9, 4, 1, true).is_err());
            drop(session);
            server.join().unwrap();
        }
    }

    pub(crate) fn account() -> Account {
        Account {
            name: "Test".into(),
            email: "sender@example.org".into(),
            username: "test-user".into(),
            imap_host: "127.0.0.1".into(),
            imap_port: 143,
            imap_security: Security::Starttls,
            smtp_host: "smtp.example.org".into(),
            smtp_port: 587,
            smtp_security: Security::Starttls,
            smtp_username: "test-user".into(),
            caldav_url: String::new(),
            remember_password: false,
        }
    }

    #[test]
    fn starttls_rejection_never_sends_login() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut a = account();
        a.imap_port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream.write_all(b"* OK test server\r\n").unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(
                line.ends_with(" STARTTLS\r\n"),
                "Unexpected plaintext command"
            );
            assert!(!line.contains("test-secret"));
            let tag = line.split_whitespace().next().unwrap();
            reader
                .get_mut()
                .write_all(format!("{tag} NO TLS unavailable\r\n").as_bytes())
                .unwrap();
            let mut remainder = String::new();
            let _ = reader.read_to_string(&mut remainder);
            assert!(!remainder.contains("LOGIN"));
            assert!(!remainder.contains("test-secret"));
        });
        let c = Credentials {
            account: a,
            password: "test-secret".into(),
            smtp_password: "test-secret".into(),
        };
        assert!(connect(&c).is_err());
        server.join().unwrap();
    }

    #[test]
    fn compose_validates_recipients_and_keeps_text_utf8() {
        let draft = Draft {
            id: new_id(),
            revision: 0,
            attachments: vec![],
            sent_folder: None,
            to: "one@example.org, two@example.org".into(),
            subject: "Grüße".into(),
            body: "Hallo Welt".into(),
        };
        let message = build_message(&account(), &draft, &[]).unwrap();
        assert_eq!(message.envelope().to().len(), 2);
        let invalid = Draft {
            to: "not an address".into(),
            ..draft
        };
        assert!(build_message(&account(), &invalid, &[]).is_err());
    }
    #[test]
    fn mime_decodes_subject_and_ignores_html_and_attachments() {
        let raw = b"From: Anna <anna@example.org>\r\nSubject: =?UTF-8?Q?Gr=C3=BC=C3=9Fe?=\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nGr=C3=BC=C3=9Fe\r\n--x\r\nContent-Type: text/html\r\n\r\n<script>bad()</script>\r\n--x\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=secret.txt\r\n\r\nnot body\r\n--x--\r\n";
        let mail = parse_header(raw, 1, true, false, raw.len() as u32).unwrap();
        assert_eq!(mail.subject, "Grüße");
        let mut displayed = mail.clone();
        populate_body(&mut displayed, raw).unwrap();
        assert_eq!(displayed.body.as_deref().unwrap().trim(), "Grüße");
        assert!(!displayed.html.unwrap().contains("script"));
        let (_, attachments) = decode_content(raw).unwrap();
        assert_eq!(attachments[0].name, "secret.txt");
        assert_eq!(attachments[0].data, b"not body");
    }
    #[test]
    fn stale_uidvalidity_and_control_characters_are_rejected() {
        assert!(verify_validity(Some(2), 1, 9).is_err());
        assert!(verify_validity(None, 1, 9).is_err());
        assert!(verify_validity(Some(1), 1, 0).is_err());
        assert!(verify_validity(Some(1), 1, 9).is_ok());
        assert!(validate_folder("INBOX\r\nLOGOUT").is_err());
    }
    #[test]
    fn caldav_rejects_plaintext_and_embedded_passwords_without_network() {
        assert!(probe_caldav("http://localhost/caldav").is_err());
        assert!(probe_caldav("https://user:secret@localhost/caldav").is_err());
    }
    #[test]
    fn multipart_roundtrip_preserves_binary_empty_files_unicode_names_and_envelope() {
        use crate::attachments::Content;
        let mut draft = crate::outbox::tests::draft();
        draft.body = "Grüße from the message body".into();
        draft.to = "one@example.org, Two <two@example.org>".into();
        let files = vec![
            Content {
                name: "Grüße.bin".into(),
                data: (0..=255).collect(),
            },
            Content {
                name: "empty.txt".into(),
                data: vec![],
            },
        ];
        let message = build_message(&account(), &draft, &files).unwrap();
        assert_eq!(envelope(&account(), &draft).unwrap(), *message.envelope());
        let raw = message.formatted();
        let (body, decoded) = decode_parts(&raw).unwrap();
        assert_eq!(body, [draft.body]);
        assert_eq!(decoded.len(), files.len());
        for (actual, expected) in decoded.iter().zip(&files) {
            assert_eq!(actual.name, expected.name);
            assert_eq!(actual.data, expected.data);
        }
    }
    #[test]
    fn excessive_mime_and_attachment_counts_are_rejected() {
        assert!(decode_parts(&vec![b'x'; MAX_MESSAGE as usize + 1]).is_err());
        let many_headers = "Content-Type: multipart/mixed; boundary=x\r\n".repeat(129);
        assert!(decode_parts(many_headers.as_bytes())
            .unwrap_err()
            .contains("komplex"));
        let mut raw = "Content-Type: multipart/mixed; boundary=x\r\n\r\n".to_string();
        for _ in 0..=crate::attachments::MAX_FILES {
            raw.push_str("--x\r\nContent-Type: application/octet-stream\r\n\r\nx\r\n");
        }
        raw.push_str("--x--\r\n");
        assert!(decode_parts(raw.as_bytes()).unwrap_err().contains("50"));
    }
    fn displayed(raw: &[u8]) -> Mail {
        let mut mail = parse_header(raw, 5, true, false, raw.len() as u32).unwrap();
        populate_body(&mut mail, raw).unwrap();
        mail
    }
    #[test]
    fn html_only_decodes_charset_and_builds_quoteable_plain_text() {
        let mail = displayed(b"Content-Type: text/html; charset=iso-8859-1\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n<h2>Gr=FC=DFe</h2><p>Hello &amp; welcome</p><a href='https://example.org/quote'>Quote</a><script>secret()</script>");
        assert!(mail.html.unwrap().contains("Grüße"));
        let text = mail.body.unwrap();
        assert!(text.contains("Grüße"));
        assert!(text.contains("Hello & welcome"));
        assert!(text.contains("https://example.org/quote"));
        assert!(!text.contains("<p>"));
        assert!(!text.contains("secret()"));
    }
    #[test]
    fn alternatives_keep_plain_text_and_choose_last_supported_html_without_duplication() {
        let mail = displayed(b"Content-Type: multipart/alternative; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nOriginal plain\r\n--x\r\nContent-Type: text/html\r\n\r\n<p>Old HTML</p>\r\n--x\r\nContent-Type: text/html\r\n\r\n<p>Preferred HTML</p>\r\n--x--\r\n");
        assert_eq!(mail.body.unwrap(), "Original plain");
        assert_eq!(mail.html.unwrap(), "<p>Preferred HTML</p>");
    }
    #[test]
    fn related_root_and_mixed_disclaimer_preserve_body_and_attachment_order() {
        let raw = b"Content-Type: multipart/mixed; boundary=m\r\n\r\n--m\r\nContent-Type: multipart/related; boundary=r; start=\"<body>\"\r\n\r\n--r\r\nContent-Type: image/png\r\nContent-ID: <logo>\r\nContent-Transfer-Encoding: base64\r\n\r\nAP8=\r\n--r\r\nContent-Type: text/html\r\nContent-ID: <body>\r\n\r\n<h2>Real body</h2><img src='cid:logo'>\r\n--r--\r\n--m\r\nContent-Type: text/plain\r\n\r\nFooter <legal> & terms\r\n--m\r\nContent-Type: text/html\r\nContent-Disposition: attachment; filename=attached.html\r\n\r\n<script>Attached only</script>\r\n--m--\r\n";
        let mail = displayed(raw);
        let html = mail.html.unwrap();
        assert!(html.contains("Real body"));
        assert!(html.contains("Footer &lt;legal&gt; &amp; terms"));
        assert!(!html.contains("Attached only"));
        let text = mail.body.unwrap();
        assert!(text.contains("Real body"));
        assert!(text.contains("Footer <legal> & terms"));
        assert_eq!(mail.attachments, ["attachment.bin", "attached.html"]);
        let (_, files) = decode_parts(raw).unwrap();
        assert_eq!(files[0].data, [0, 255]);
        assert_eq!(files[1].data, b"<script>Attached only</script>");
    }
    #[test]
    fn oversized_html_keeps_original_plain_alternative_and_explains_fallback() {
        let raw = format!("Content-Type: multipart/alternative; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nStill readable\r\n--x\r\nContent-Type: text/html\r\n\r\n{}\r\n--x--\r\n", "x".repeat(crate::html::MAX_HTML + 1));
        let mail = displayed(raw.as_bytes());
        assert!(mail.html.is_none());
        assert_eq!(mail.body.as_deref(), Some("Still readable"));
        assert!(mail.html_warning.unwrap().contains("2 MiB"));
    }
    #[test]
    fn broken_html_transfer_encoding_does_not_hide_plain_alternative() {
        let mail = displayed(b"Content-Type: multipart/alternative; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nReadable fallback\r\n--x\r\nContent-Type: text/html\r\nContent-Transfer-Encoding: base64\r\n\r\na\r\n--x--\r\n");
        assert_eq!(mail.body.as_deref(), Some("Readable fallback"));
        assert!(mail.html.is_none());
        assert!(mail.html_warning.unwrap().contains("dekodiert"));
    }
}
