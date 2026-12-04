mod attachments;
mod folders;
mod html;
mod mail;
mod outbox;
mod remote_content;
mod settings;
mod smtp;
mod watch;
use mail::{Account, Credentials, Draft, Folder, Mail, Snapshot};
use mail_store::Store;
use std::sync::{Arc, Mutex};
use tauri::Manager;
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

pub(crate) type Result<T> = std::result::Result<T, String>;
pub(crate) struct Backend {
    store: Store,
    credentials: Mutex<Option<Credentials>>,
    operation: Mutex<()>,
    watcher: Mutex<watch::Watcher>,
}

impl Backend {
    fn account(&self) -> Result<Account> {
        self.store
            .get("account-v1")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Bitte verbinden Sie zuerst Ihr Konto.".into())
    }
    fn credentials(&self) -> Result<Credentials> {
        let mut current = self
            .credentials
            .lock()
            .map_err(|_| "Kontozustand nicht verfügbar.")?;
        if let Some(c) = current.as_ref() {
            return Ok(c.clone());
        }
        let account = self.account()?;
        if !account.remember_password {
            return Err("Bitte verbinden Sie zuerst Ihr Konto.".into());
        }
        let c = Credentials::resolve(account, String::new(), String::new())?;
        *current = Some(c.clone());
        Ok(c)
    }
    fn check_account(&self, identity: &str) -> Result<Account> {
        let account = self.account()?;
        if account.identity() != identity {
            return Err("Das aktive Konto hat sich geändert. Bitte erneut öffnen.".into());
        }
        Ok(account)
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|_| "Der Hintergrundauftrag wurde unterbrochen.".to_string())?
}

#[tauri::command]
async fn load_account(state: tauri::State<'_, Arc<Backend>>) -> Result<Option<Account>> {
    let state = Arc::clone(&state);
    blocking(move || {
        state
            .store
            .get("account-v1")
            .map_err(|e| format!("Kontoeinstellungen konnten nicht gelesen werden: {e}"))
    })
    .await
}

#[tauri::command]
async fn connect_account(
    state: tauri::State<'_, Arc<Backend>>,
    account: Account,
    password: String,
    smtp_password: String,
) -> Result<Vec<Folder>> {
    let state = Arc::clone(&state);
    blocking(move || {
        let _guard = state
            .operation
            .lock()
            .map_err(|_| "Kontozustand nicht verfügbar.")?;
        account.validate()?;
        let credentials = Credentials::resolve(account, password, smtp_password)?;
        let folders = mail::folders(&credentials)?;
        mail::test_smtp(&credentials)?;
        credentials.persist()?;
        state
            .store
            .batch(&[
                (
                    "account-v1".into(),
                    Some(serde_json::to_vec(&credentials.account).unwrap()),
                ),
                (
                    format!("folders-v1:{}", credentials.account.identity()),
                    Some(serde_json::to_vec(&folders).unwrap()),
                ),
            ])
            .map_err(|e| format!("Konto konnte nicht gespeichert werden: {e}"))?;
        *state
            .credentials
            .lock()
            .map_err(|_| "Kontozustand nicht verfügbar.")? = Some(credentials);
        Ok(folders)
    })
    .await
}

#[tauri::command]
async fn watch_mailbox(
    state: tauri::State<'_, Arc<Backend>>,
    account_id: String,
    folder: String,
) -> Result<watch::Update> {
    let state = Arc::clone(&state);
    blocking(move || {
        state.check_account(&account_id)?;
        mail::validate_folder(&folder)?;
        // IDLE has its own connection and never holds the foreground operation lock.
        let mut watcher = match state.watcher.try_lock() {
            Ok(watcher) => watcher,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(watch::Update::pending()),
            Err(_) => return Err("IMAP-Überwachung nicht verfügbar.".into()),
        };
        watcher.wait(&state.credentials()?, &folder)
    })
    .await
}

#[tauri::command]
async fn list_messages(state: tauri::State<'_, Arc<Backend>>, folder: String) -> Result<Snapshot> {
    let state = Arc::clone(&state);
    blocking(move || {
        let _guard = state.operation.lock().map_err(|_| "Kontozustand nicht verfügbar.")?;
        let account = state.account()?;
        let key = snapshot_key(&account.identity(), &folder);
        match state.credentials().and_then(|c| mail::list(&c, &folder)) {
            Ok(snapshot) => {
                state.store.put(&key, &snapshot).map_err(|e| format!("Nachrichten wurden empfangen, konnten aber nicht lokal gespeichert werden: {e}"))?;
                Ok(snapshot)
            }
            Err(error) => match state.store.get::<Snapshot>(&key).map_err(|e| e.to_string())? {
                Some(mut cached) => { cached.offline = true; cached.warning = Some(error); Ok(cached) }
                None => Err(error),
            }
        }
    }).await
}

#[tauri::command]
async fn read_message(
    state: tauri::State<'_, Arc<Backend>>,
    folder: String,
    uid: u32,
    uid_validity: u32,
) -> Result<Mail> {
    let state = Arc::clone(&state);
    blocking(move || {
        let _guard = state
            .operation
            .lock()
            .map_err(|_| "Kontozustand nicht verfügbar.")?;
        let account = state.account()?;
        let key = mail_store::message_key(&account.identity(), &folder, uid_validity, uid);
        if let Some(mut cached) = state.store.get::<Mail>(&key).map_err(|e| e.to_string())? {
            if let Some(updated) = attachments::upgrade_cached(&state.store, &account.identity(), &folder, uid_validity, cached.clone())? { return Ok(updated); }
            // Pre-0.3 caches have no MIME. Attempt one fetch, but preserve offline reading.
            if let Ok((updated, raw)) = state.credentials().and_then(|c| mail::read(&c, &folder, uid, uid_validity)) {
                attachments::cache_message(&state.store, &account.identity(), &folder, uid_validity, &updated, &raw)?;
                return Ok(updated);
            }
            cached.html = None;
            cached.links.clear();
            cached.html_warning = Some("Für HTML aus älteren gespeicherten Nachrichten ist ein erneuter Online-Abruf nötig.".into());
            if cached.body.as_deref() == Some("Diese Nachricht enthält keinen Nur-Text-Inhalt. Sichere HTML-Darstellung folgt in einer nächsten Version.") { cached.body = None; }
            return Ok(cached);
        }
        let credentials = state.credentials()?;
        let (mail, raw) = mail::read(&credentials, &folder, uid, uid_validity)?;
        attachments::cache_message(
            &state.store,
            &account.identity(),
            &folder,
            uid_validity,
            &mail,
            &raw,
        )?;
        Ok(mail)
    })
    .await
}

// File paths are obtained only through native dialogs, never through IPC arguments.
#[tauri::command]
async fn pick_attachments(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<Backend>>,
    account_id: String,
    draft: Draft,
    title: String,
) -> Result<Option<Draft>> {
    let state = Arc::clone(&state);
    blocking(move || {
        state.check_account(&account_id)?;
        let mut picker = app.dialog().file().set_title(title);
        if let Some(window) = app.get_webview_window("main") {
            picker = picker.set_parent(&window);
        }
        let Some(files) = picker.blocking_pick_files() else {
            return Ok(None);
        };
        let paths = files
            .into_iter()
            .map(|file| {
                file.into_path()
                    .map_err(|_| "Ungültiger Dateipfad.".to_string())
            })
            .collect::<Result<Vec<_>>>()?;
        let _guard = state
            .operation
            .lock()
            .map_err(|_| "Kontozustand nicht verfügbar.")?;
        state.check_account(&account_id)?;
        attachments::import(&state.store, &account_id, draft, &paths).map(Some)
    })
    .await
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttachmentLocation {
    account_id: String,
    folder: String,
    uid: u32,
    uid_validity: u32,
    index: usize,
    name: String,
}
#[tauri::command]
async fn save_attachment(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<Backend>>,
    location: AttachmentLocation,
    title: String,
) -> Result<bool> {
    let state = Arc::clone(&state);
    blocking(move || {
        let file = {
            let _guard = state
                .operation
                .lock()
                .map_err(|_| "Kontozustand nicht verfügbar.")?;
            state.check_account(&location.account_id)?;
            let raw = match attachments::cached_raw(
                &state.store,
                &location.account_id,
                &location.folder,
                location.uid_validity,
                location.uid,
            )? {
                Some(raw) => raw,
                None => {
                    let (message, raw) = mail::read(
                        &state.credentials()?,
                        &location.folder,
                        location.uid,
                        location.uid_validity,
                    )?;
                    attachments::cache_message(
                        &state.store,
                        &location.account_id,
                        &location.folder,
                        location.uid_validity,
                        &message,
                        &raw,
                    )?;
                    raw
                }
            };
            mail::decode_parts(&raw)?
                .1
                .into_iter()
                .nth(location.index)
                .ok_or("Dieser Anhang ist nicht verfügbar.")?
        };
        if file.name != attachments::safe_name(&location.name) {
            return Err(
                "Die Anhangliste wurde aktualisiert. Bitte die Nachricht erneut öffnen.".into(),
            );
        }
        let mut picker = app
            .dialog()
            .file()
            .set_title(title)
            .set_file_name(&file.name);
        if let Some(window) = app.get_webview_window("main") {
            picker = picker.set_parent(&window);
        }
        let Some(destination) = picker.blocking_save_file() else {
            return Ok(false);
        };
        let path = destination
            .into_path()
            .map_err(|_| "Ungültiger Dateipfad.")?;
        attachments::save_to(&path, &file.data)?;
        Ok(true)
    })
    .await
}

#[tauri::command]
async fn forward_attachments(
    state: tauri::State<'_, Arc<Backend>>,
    account_id: String,
    folder: String,
    uid: u32,
    uid_validity: u32,
    draft: Draft,
) -> Result<Draft> {
    let state = Arc::clone(&state);
    blocking(move || {
        let _guard = state
            .operation
            .lock()
            .map_err(|_| "Kontozustand nicht verfügbar.")?;
        state.check_account(&account_id)?;
        let raw =
            match attachments::cached_raw(&state.store, &account_id, &folder, uid_validity, uid)? {
                Some(raw) => raw,
                None => {
                    let (message, raw) =
                        mail::read(&state.credentials()?, &folder, uid, uid_validity)?;
                    attachments::cache_message(
                        &state.store,
                        &account_id,
                        &folder,
                        uid_validity,
                        &message,
                        &raw,
                    )?;
                    raw
                }
            };
        let files = mail::decode_parts(&raw)?.1;
        attachments::add_files(&state.store, &account_id, draft, files)
    })
    .await
}

#[tauri::command]
async fn set_flag(
    state: tauri::State<'_, Arc<Backend>>,
    folder: String,
    uid: u32,
    uid_validity: u32,
    kind: String,
    value: bool,
) -> Result<()> {
    let state = Arc::clone(&state);
    blocking(move || {
        let _guard = state
            .operation
            .lock()
            .map_err(|_| "Kontozustand nicht verfügbar.")?;
        let credentials = state.credentials()?;
        mail::set_flag(&credentials, &folder, uid, uid_validity, &kind, value)?;
        let identity = credentials.account.identity();
        let snapshot_key = snapshot_key(&identity, &folder);
        let body_key = mail_store::message_key(&identity, &folder, uid_validity, uid);
        let update = |m: &mut Mail| {
            if kind == "seen" {
                m.unread = !value;
            } else {
                m.flagged = value;
            }
        };
        let mut changes = vec![];
        if let Some(mut snapshot) = state
            .store
            .get::<Snapshot>(&snapshot_key)
            .map_err(|e| e.to_string())?
        {
            if snapshot.uid_validity == uid_validity {
                if let Some(m) = snapshot.messages.iter_mut().find(|m| m.uid == uid) {
                    update(m);
                }
                changes.push((snapshot_key, Some(serde_json::to_vec(&snapshot).unwrap())));
            }
        }
        if let Some(mut m) = state
            .store
            .get::<Mail>(&body_key)
            .map_err(|e| e.to_string())?
        {
            update(&mut m);
            changes.push((body_key, Some(serde_json::to_vec(&m).unwrap())));
        }
        state.store.batch(&changes).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
async fn set_message_tag(
    state: tauri::State<'_, Arc<Backend>>,
    account_id: String,
    folder: String,
    uid: u32,
    uid_validity: u32,
    tag: u8,
    value: bool,
) -> Result<Vec<u8>> {
    let state = Arc::clone(&state);
    blocking(move || {
        let _guard = state
            .operation
            .lock()
            .map_err(|_| "Kontozustand nicht verfügbar.")?;
        state.check_account(&account_id)?;
        let credentials = state.credentials()?;
        let tags = mail::set_tag(&credentials, &folder, uid, uid_validity, tag, value)?;
        cache_tags(&state.store, &account_id, &folder, uid_validity, uid, &tags)?;
        Ok(tags)
    })
    .await
}

fn cache_tags(
    store: &Store,
    account: &str,
    folder: &str,
    validity: u32,
    uid: u32,
    tags: &[u8],
) -> Result<()> {
    let snapshot_key = snapshot_key(account, folder);
    let body_key = mail_store::message_key(account, folder, validity, uid);
    let mut changes = vec![];
    if let Some(mut snapshot) = store
        .get::<Snapshot>(&snapshot_key)
        .map_err(|e| e.to_string())?
    {
        if snapshot.uid_validity == validity {
            if let Some(message) = snapshot
                .messages
                .iter_mut()
                .find(|message| message.uid == uid)
            {
                message.tags = tags.to_vec();
            }
            changes.push((snapshot_key, Some(serde_json::to_vec(&snapshot).unwrap())));
        }
    }
    if let Some(mut message) = store.get::<Mail>(&body_key).map_err(|e| e.to_string())? {
        message.tags = tags.to_vec();
        changes.push((body_key, Some(serde_json::to_vec(&message).unwrap())));
    }
    store.batch(&changes).map_err(|e| e.to_string())
}

fn snapshot_key(account: &str, folder: &str) -> String {
    serde_json::to_string(&("snapshot-v1", account, folder)).unwrap()
}

#[derive(serde::Serialize)]
struct Startup {
    account: Account,
    folders: Vec<Folder>,
    snapshot: Option<Snapshot>,
}
#[tauri::command]
async fn load_startup(state: tauri::State<'_, Arc<Backend>>) -> Result<Option<Startup>> {
    let state = Arc::clone(&state);
    blocking(move || {
        let Some(account) = state
            .store
            .get::<Account>("account-v1")
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        let folders = state
            .store
            .get(&format!("folders-v1:{}", account.identity()))
            .map_err(|e| e.to_string())?
            .unwrap_or_else(|| {
                vec![Folder {
                    name: "INBOX".into(),
                    label: "INBOX".into(),
                    selectable: true,
                    role: Some("inbox".into()),
                }]
            });
        let mut snapshot = state
            .store
            .get::<Snapshot>(&snapshot_key(&account.identity(), "INBOX"))
            .map_err(|e| e.to_string())?;
        if let Some(s) = snapshot.as_mut() {
            s.offline = true;
            s.warning = None;
        }
        Ok(Some(Startup {
            account,
            folders,
            snapshot,
        }))
    })
    .await
}

#[tauri::command]
async fn list_folders(state: tauri::State<'_, Arc<Backend>>) -> Result<Vec<Folder>> {
    let state = Arc::clone(&state);
    blocking(move || {
        let _guard = state
            .operation
            .lock()
            .map_err(|_| "Kontozustand nicht verfügbar.")?;
        let c = state.credentials()?;
        let folders = mail::folders(&c)?;
        state
            .store
            .put(&format!("folders-v1:{}", c.account.identity()), &folders)
            .map_err(|e| e.to_string())?;
        Ok(folders)
    })
    .await
}

#[tauri::command]
async fn move_message(
    state: tauri::State<'_, Arc<Backend>>,
    folder: String,
    target: String,
    uid: u32,
    uid_validity: u32,
) -> Result<()> {
    let state = Arc::clone(&state);
    blocking(move || {
        let _guard = state
            .operation
            .lock()
            .map_err(|_| "Kontozustand nicht verfügbar.")?;
        let c = state.credentials()?;
        let mut session = mail::connect(&c)?;
        let result = folders::move_on(&mut session, &folder, &target, uid, uid_validity);
        let _ = session.logout();
        // Also invalidate after an ambiguous failure; never show a stale cache as authoritative.
        state
            .store
            .batch(&[
                (snapshot_key(&c.account.identity(), &folder), None),
                (snapshot_key(&c.account.identity(), &target), None),
            ])
            .map_err(|e| e.to_string())?;
        result
    })
    .await
}

#[tauri::command]
async fn local_work(
    state: tauri::State<'_, Arc<Backend>>,
    account_id: String,
) -> Result<(Vec<Draft>, Vec<outbox::Submission>)> {
    let state = Arc::clone(&state);
    blocking(move || {
        let _guard = state
            .operation
            .lock()
            .map_err(|_| "Kontozustand nicht verfügbar.")?;
        state.check_account(&account_id)?;
        Ok((
            outbox::drafts(&state.store, &account_id)?,
            outbox::history(&state.store, &account_id)?,
        ))
    })
    .await
}
#[tauri::command]
async fn save_draft(
    state: tauri::State<'_, Arc<Backend>>,
    account_id: String,
    draft: Draft,
) -> Result<()> {
    let state = Arc::clone(&state);
    blocking(move || {
        let _guard = state
            .operation
            .lock()
            .map_err(|_| "Kontozustand nicht verfügbar.")?;
        state.check_account(&account_id)?;
        outbox::save_draft(&state.store, &account_id, &draft)
    })
    .await
}
#[tauri::command]
async fn delete_draft(
    state: tauri::State<'_, Arc<Backend>>,
    account_id: String,
    id: String,
) -> Result<()> {
    let state = Arc::clone(&state);
    blocking(move || {
        let _guard = state
            .operation
            .lock()
            .map_err(|_| "Kontozustand nicht verfügbar.")?;
        state.check_account(&account_id)?;
        outbox::delete_draft(&state.store, &account_id, &id)
    })
    .await
}
#[tauri::command]
async fn send_message(
    state: tauri::State<'_, Arc<Backend>>,
    account_id: String,
    draft: Draft,
    sent_folder: String,
) -> Result<outbox::Submission> {
    let state = Arc::clone(&state);
    blocking(move || {
        let _guard = state
            .operation
            .lock()
            .map_err(|_| "Kontozustand nicht verfügbar.")?;
        let account = state.check_account(&account_id)?;
        let c = state.credentials()?;
        outbox::send(
            &state.store,
            &account,
            draft,
            sent_folder,
            &mut outbox::Network::new(&c, &state.store),
        )
    })
    .await
}

#[tauri::command]
async fn load_message_images(
    state: tauri::State<'_, Arc<Backend>>,
    location: MessageLocation,
    indices: Vec<usize>,
) -> Result<remote_content::Loaded> {
    let state = Arc::clone(&state);
    blocking(move || {
        let sources = {
            let _guard = state
                .operation
                .lock()
                .map_err(|_| "Kontozustand nicht verfügbar.")?;
            state.check_account(&location.account_id)?;
            let key = mail_store::message_key(
                &location.account_id,
                &location.folder,
                location.uid_validity,
                location.uid,
            );
            let message = state
                .store
                .get::<Mail>(&key)
                .map_err(|e| e.to_string())?
                .ok_or("Bitte öffnen Sie die Nachricht erneut.")?;
            if message.body_version != mail::BODY_VERSION {
                return Err("Bitte öffnen Sie die Nachricht erneut.".into());
            }
            message.remote_images
        };
        remote_content::load(&sources, &indices)
    })
    .await
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageLocation {
    account_id: String,
    folder: String,
    uid: u32,
    uid_validity: u32,
}

#[tauri::command]
async fn open_web_link(app: tauri::AppHandle, url: String) -> Result<()> {
    let url = html::web_url(&url)?;
    blocking(move || {
        app.opener()
            .open_url(url, None::<&str>)
            .map_err(|_| "Der Link konnte nicht im Browser geöffnet werden.".into())
    })
    .await
}

#[tauri::command]
async fn probe_caldav(url: String) -> Result<String> {
    blocking(move || mail::probe_caldav(&url)).await
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_opener::Builder::new()
                .open_js_links_on_click(false)
                .build(),
        )
        .setup(|app| {
            let data = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data)?;
            let store = Store::open(&data.join("email.redb"))
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            app.manage(Arc::new(Backend {
                store,
                credentials: Mutex::new(None),
                operation: Mutex::new(()),
                watcher: Mutex::new(watch::Watcher::default()),
            }));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            load_account,
            connect_account,
            list_messages,
            watch_mailbox,
            read_message,
            pick_attachments,
            save_attachment,
            forward_attachments,
            set_flag,
            set_message_tag,
            load_startup,
            list_folders,
            local_work,
            delete_draft,
            move_message,
            save_draft,
            send_message,
            probe_caldav,
            open_web_link,
            load_message_images,
            settings::load_settings,
            settings::save_settings
        ])
        .run(tauri::generate_context!())
        .expect("email konnte nicht gestartet werden");
}

#[cfg(test)]
mod tag_cache_tests {
    use super::*;

    #[test]
    fn tags_survive_reopen_without_leaking_across_accounts_folders_or_uidvalidity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tags.redb");
        let message: Mail = serde_json::from_value(serde_json::json!({
            "uid": 9, "from": "a@example.org", "replyTo": "", "to": "b@example.org",
            "subject": "Tagged message", "date": "", "unread": true,
            "flagged": true, "size": 20, "body": "Message", "attachments": []
        }))
        .unwrap();
        {
            let store = Store::open(&path).unwrap();
            for (account, folder) in [("a", "INBOX"), ("a", "Sent"), ("b", "INBOX")] {
                store
                    .put(
                        &snapshot_key(account, folder),
                        &Snapshot {
                            messages: vec![message.clone()],
                            uid_validity: 4,
                            offline: true,
                            warning: None,
                        },
                    )
                    .unwrap();
                for validity in [3, 4] {
                    store
                        .put(
                            &mail_store::message_key(account, folder, validity, 9),
                            &message,
                        )
                        .unwrap();
                }
            }
            cache_tags(&store, "a", "INBOX", 4, 9, &[1, 4]).unwrap();
        }
        let store = Store::open(&path).unwrap();
        let saved = store
            .get::<Snapshot>(&snapshot_key("a", "INBOX"))
            .unwrap()
            .unwrap();
        assert_eq!(saved.messages[0].tags, vec![1, 4]);
        assert!(saved.messages[0].unread && saved.messages[0].flagged);
        for (account, folder, validity) in [
            ("a", "INBOX", 4),
            ("a", "INBOX", 3),
            ("a", "Sent", 4),
            ("b", "INBOX", 4),
        ] {
            let cached = store
                .get::<Mail>(&mail_store::message_key(account, folder, validity, 9))
                .unwrap()
                .unwrap();
            assert_eq!(
                cached.tags,
                if account == "a" && folder == "INBOX" && validity == 4 {
                    vec![1, 4]
                } else {
                    vec![]
                }
            );
        }
        // An older operation must not recolor a replacement snapshot with reused UIDs.
        cache_tags(&store, "a", "INBOX", 3, 9, &[2]).unwrap();
        let current = store
            .get::<Snapshot>(&snapshot_key("a", "INBOX"))
            .unwrap()
            .unwrap();
        assert_eq!(current.messages[0].tags, vec![1, 4]);
    }
}
