//! IMAP access: connect (implicit TLS or enforced STARTTLS, OS trust store), log
//! in, list folders and fetch message summaries.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use async_imap::imap_proto::BodyStructure;
use async_imap::types::{Fetch, Flag, Name, NameAttribute};
use async_imap::{Client, Session};
use futures::TryStreamExt;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

use crate::account::{Security, ServerConfig};
use fuu_i18n::tr;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImapError {
    Connect(String),
    Tls(String),
    Auth(String),
    Protocol(String),
    Timeout,
}

impl std::fmt::Display for ImapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(e) => f.write_str(&tr!("Cannot connect to the server: {0}", e)),
            Self::Tls(e) => f.write_str(&tr!("Cannot set up an encrypted connection: {0}", e)),
            Self::Auth(e) => f.write_str(&tr!("Cannot sign in (check the user name and password): {0}", e)),
            Self::Protocol(e) => f.write_str(&tr!("Talking to the IMAP server failed: {0}", e)),
            Self::Timeout => f.write_str(tr!("The server did not answer (timed out)")),
        }
    }
}

impl std::error::Error for ImapError {}

fn protocol(e: impl std::fmt::Display) -> ImapError {
    ImapError::Protocol(e.to_string())
}

async fn timed<T>(limit: Duration, fut: impl std::future::Future<Output = Result<T, ImapError>>) -> Result<T, ImapError> {
    tokio::time::timeout(limit, fut).await.map_err(|_| ImapError::Timeout)?
}

/// The connection under the IMAP client.
#[derive(Debug)]
pub enum Stream {
    Tls(Box<TlsStream<TcpStream>>),
    #[cfg(feature = "insecure-test-transport")]
    Plain(TcpStream),
}

impl AsyncRead for Stream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            #[cfg(feature = "insecure-test-transport")]
            Stream::Plain(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
            #[cfg(feature = "insecure-test-transport")]
            Stream::Plain(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
            #[cfg(feature = "insecure-test-transport")]
            Stream::Plain(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            #[cfg(feature = "insecure-test-transport")]
            Stream::Plain(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

pub type ImapSession = Session<Stream>;

/// TLS connector verifying certificates (OS trust store, Mozilla roots fallback).
fn tls_connector() -> Result<TlsConnector, ImapError> {
    crate::tls::client_config().map(TlsConnector::from).map_err(ImapError::Tls)
}

async fn tcp(server: &ServerConfig) -> Result<TcpStream, ImapError> {
    timed(CONNECT_TIMEOUT, async {
        TcpStream::connect((server.host.as_str(), server.port))
            .await
            .map_err(|e| ImapError::Connect(e.to_string()))
    })
    .await
}

async fn tls_upgrade(server: &ServerConfig, tcp: TcpStream) -> Result<Stream, ImapError> {
    let name = ServerName::try_from(server.host.clone()).map_err(|e| ImapError::Tls(e.to_string()))?;
    let tls = timed(CONNECT_TIMEOUT, async {
        tls_connector()?.connect(name, tcp).await.map_err(|e| ImapError::Tls(e.to_string()))
    })
    .await?;
    Ok(Stream::Tls(Box::new(tls)))
}

/// Open a connection and read the server greeting.
pub async fn connect(server: &ServerConfig) -> Result<Client<Stream>, ImapError> {
    match server.security {
        Security::Tls => {
            let stream = tls_upgrade(server, tcp(server).await?).await?;
            let mut client = Client::new(stream);
            timed(COMMAND_TIMEOUT, async { client.read_response().await.map_err(protocol) }).await?;
            Ok(client)
        }
        Security::StartTls => {
            let mut plain = Client::new(tcp(server).await?);
            timed(COMMAND_TIMEOUT, async { plain.read_response().await.map_err(protocol) }).await?;
            timed(COMMAND_TIMEOUT, async {
                plain.run_command_and_check_ok("STARTTLS", None).await.map_err(|e| ImapError::Tls(format!("STARTTLS: {e}")))
            })
            .await?;
            let stream = tls_upgrade(server, plain.into_inner()).await?;
            Ok(Client::new(stream))
        }
        #[cfg(feature = "insecure-test-transport")]
        Security::InsecurePlainForTests => {
            let mut client = Client::new(Stream::Plain(tcp(server).await?));
            timed(COMMAND_TIMEOUT, async { client.read_response().await.map_err(protocol) }).await?;
            Ok(client)
        }
    }
}

/// What an account logs in with.
#[derive(Clone)]
pub enum Credential {
    Password(String),
    /// OAuth 2.0 access token (SASL XOAUTH2).
    Bearer(String),
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print secrets.
        f.write_str(match self {
            Credential::Password(_) => "Password(..)",
            Credential::Bearer(_) => "Bearer(..)",
        })
    }
}

/// XOAUTH2 for async-imap: the first challenge gets the initial response; after
/// a failure the server sends an error challenge, answered with an empty line.
struct XOAuth2 {
    payload: String,
    sent: bool,
}

impl async_imap::Authenticator for XOAuth2 {
    type Response = String;
    fn process(&mut self, _challenge: &[u8]) -> String {
        if self.sent {
            String::new()
        } else {
            self.sent = true;
            self.payload.clone()
        }
    }
}

pub async fn login(server: &ServerConfig, username: &str, credential: &Credential) -> Result<ImapSession, ImapError> {
    let client = connect(server).await?;
    timed(COMMAND_TIMEOUT, async {
        match credential {
            Credential::Password(password) => {
                client.login(username, password).await.map_err(|(e, _)| ImapError::Auth(e.to_string()))
            }
            Credential::Bearer(token) => {
                let auth = XOAuth2 { payload: crate::oauth::xoauth2(username, token), sent: false };
                client.authenticate("XOAUTH2", auth).await.map_err(|(e, _)| ImapError::Auth(e.to_string()))
            }
        }
    })
    .await
}

/// What a folder is for, from SPECIAL-USE attributes or well-known names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FolderRole {
    Inbox,
    Drafts,
    Sent,
    Archive,
    Junk,
    Trash,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// Raw (modified UTF-7) path used in IMAP commands.
    pub path: String,
    /// Human-readable, decoded path.
    pub display: String,
    pub role: FolderRole,
    pub selectable: bool,
}

fn role_from_name(display: &str) -> FolderRole {
    let leaf = display.rsplit(['/', '.']).next().unwrap_or(display).to_lowercase();
    match leaf.as_str() {
        "inbox" => FolderRole::Inbox,
        "drafts" | "draft" | "下書き" => FolderRole::Drafts,
        "sent" | "sent items" | "sent messages" | "sent mail" | "送信済み" | "送信済みメール" | "送信済みアイテム" => FolderRole::Sent,
        "archive" | "archives" | "all mail" | "すべてのメール" | "アーカイブ" => FolderRole::Archive,
        "junk" | "spam" | "junk e-mail" | "junk email" | "迷惑メール" => FolderRole::Junk,
        "trash" | "deleted items" | "deleted messages" | "bin" | "ゴミ箱" | "ごみ箱" | "削除済みアイテム" => FolderRole::Trash,
        _ => FolderRole::Other,
    }
}

pub fn folder_from_parts(path: &str, attributes: &[NameAttribute<'_>]) -> Folder {
    let display = utf7_imap::decode_utf7_imap(path.to_owned());
    let mut role = None;
    let mut selectable = true;
    for attribute in attributes {
        match attribute {
            NameAttribute::NoSelect => selectable = false,
            NameAttribute::Drafts => role = Some(FolderRole::Drafts),
            NameAttribute::Sent => role = Some(FolderRole::Sent),
            NameAttribute::Archive | NameAttribute::All => role = role.or(Some(FolderRole::Archive)),
            NameAttribute::Junk => role = Some(FolderRole::Junk),
            NameAttribute::Trash => role = Some(FolderRole::Trash),
            _ => {}
        }
    }
    let role = if path.eq_ignore_ascii_case("INBOX") { FolderRole::Inbox } else { role.unwrap_or_else(|| role_from_name(&display)) };
    Folder { path: path.to_owned(), display, role, selectable }
}

fn folder_from_name(name: &Name) -> Folder {
    folder_from_parts(name.name(), name.attributes())
}

/// Inbox first, then the special folders, then everything else by name.
pub fn sort_folders(folders: &mut [Folder]) {
    folders.sort_by(|a, b| a.role.cmp(&b.role).then_with(|| a.display.to_lowercase().cmp(&b.display.to_lowercase())));
}

pub async fn list_folders(session: &mut ImapSession) -> Result<Vec<Folder>, ImapError> {
    let mut folders: Vec<Folder> = timed(COMMAND_TIMEOUT, async {
        let names: Vec<Name> = session.list(Some(""), Some("*")).await.map_err(protocol)?.try_collect().await.map_err(protocol)?;
        Ok(names.iter().map(folder_from_name).collect())
    })
    .await?;
    sort_folders(&mut folders);
    Ok(folders)
}

/// One row of the message list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageSummary {
    pub uid: u32,
    pub subject: String,
    pub from_name: String,
    pub from_email: String,
    /// Seconds since the Unix epoch (server INTERNALDATE).
    pub date: i64,
    pub seen: bool,
    pub answered: bool,
    pub flagged: bool,
    /// The message carries attachments (from BODYSTRUCTURE).
    pub attachment: bool,
    /// Message-ID without angle brackets (from ENVELOPE; may be empty).
    pub message_id: String,
    /// Message-IDs named by In-Reply-To (from ENVELOPE), without brackets.
    pub in_reply_to: Vec<String>,
}

impl MessageSummary {
    /// Whether the message belongs to an exchange of more than one message,
    /// judged from the list alone (no extra IMAP round trips): it replies to
    /// something, it was answered, or another message in `page` replies to it.
    pub fn in_thread(&self, page: &[MessageSummary]) -> bool {
        !self.in_reply_to.is_empty()
            || self.answered
            || (!self.message_id.is_empty() && page.iter().any(|m| m.in_reply_to.iter().any(|id| id == &self.message_id)))
    }
}

/// Message-IDs in an ENVELOPE field such as `<a@x> <b@y>`: the bracketed
/// tokens, or the whole trimmed value when it has no brackets.
fn envelope_ids(raw: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(raw);
    let mut ids: Vec<String> = text.split('<').skip(1).filter_map(|part| part.split_once('>').map(|(id, _)| id.trim().to_owned())).collect();
    if ids.is_empty() && !text.trim().is_empty() && !text.contains(['<', '>']) {
        ids.push(text.trim().to_owned());
    }
    ids.retain(|id| !id.is_empty() && !id.chars().any(char::is_whitespace));
    ids
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FolderPage {
    pub uid_validity: Option<u32>,
    pub exists: u32,
    /// Newest first.
    pub messages: Vec<MessageSummary>,
}

/// A conversation member, identified by both folder and UID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationMessage {
    pub folder: String,
    pub summary: MessageSummary,
}

#[derive(Debug)]
struct ConversationCandidate {
    message: ConversationMessage,
    ids: Vec<String>,
}

fn conversation_ids(raw: &[u8]) -> Vec<String> {
    use fuu_parser::MessageParser;
    let Ok(parsed) = fuu_parser::mailparser::MailParserEngine.parse(raw, &fuu_parser::ParseLimits::default()) else {
        return Vec::new();
    };
    let headers = parsed.headers;
    headers.message_id.into_iter().chain(headers.in_reply_to).chain(headers.references)
        .map(|id| id.trim().trim_start_matches('<').trim_end_matches('>').to_owned())
        // Only valid, bounded ASCII Message-IDs are sent as IMAP search keys.
        .filter(|id| !id.is_empty() && id.len() <= 998 && id.bytes().all(|b| (33..=126).contains(&b)))
        .collect()
}

fn candidate(folder: &str, fetch: &Fetch) -> Option<ConversationCandidate> {
    Some(ConversationCandidate {
        message: ConversationMessage { folder: folder.to_owned(), summary: summary_from_fetch(fetch)? },
        ids: fetch.header().map(conversation_ids).unwrap_or_default(),
    })
}

/// Find messages connected by RFC 5322 threading headers in the current and
/// Sent folders. Searches are read-only; message bodies are not downloaded.
pub async fn fetch_conversation(
    session: &mut ImapSession, folder: &str, sent: Option<&str>, uid: u32,
) -> Result<Vec<ConversationMessage>, ImapError> {
    use std::collections::{HashSet, VecDeque};
    timed(COMMAND_TIMEOUT, async {
        session.examine(folder).await.map_err(protocol)?;
        let seed: Vec<Fetch> = session.uid_fetch(uid.to_string(), "(UID FLAGS INTERNALDATE ENVELOPE BODYSTRUCTURE BODY.PEEK[HEADER])")
            .await.map_err(protocol)?.try_collect().await.map_err(protocol)?;
        let first = seed.iter().find(|f| f.uid == Some(uid)).and_then(|f| candidate(folder, f))
            .ok_or_else(|| ImapError::Protocol(tr!("Message UID {0} not found", uid)))?;
        let mut ids = HashSet::new();
        let mut pending = VecDeque::new();
        for id in &first.ids { if ids.insert(id.clone()) { pending.push_back(id.clone()); } }
        let mut seen = HashSet::new();
        seen.insert((folder.to_owned(), uid));
        let mut messages = vec![first.message];
        let mut folders = vec![folder];
        if let Some(sent) = sent.filter(|s| *s != folder) { folders.push(sent); }
        while let Some(id) = pending.pop_front() {
            // IMAP quoted strings require escaping, even for a valid Message-ID.
            let quoted = id.replace('\\', "\\\\").replace('"', "\\\"");
            let query = format!("OR OR HEADER Message-ID \"{quoted}\" HEADER In-Reply-To \"{quoted}\" HEADER References \"{quoted}\"");
            for path in &folders {
                session.examine(*path).await.map_err(protocol)?;
                let found = session.uid_search(&query).await.map_err(protocol)?;
                let sequence = found.into_iter().filter(|u| !seen.contains(&(path.to_string(), *u)))
                    .map(|u| u.to_string()).collect::<Vec<_>>().join(",");
                if sequence.is_empty() { continue; }
                let fetches: Vec<Fetch> = session.uid_fetch(sequence, "(UID FLAGS INTERNALDATE ENVELOPE BODYSTRUCTURE BODY.PEEK[HEADER])")
                    .await.map_err(protocol)?.try_collect().await.map_err(protocol)?;
                for fetch in &fetches {
                    let Some(item) = candidate(path, fetch) else { continue };
                    // SEARCH HEADER is a substring search, so verify exact IDs.
                    if !item.ids.iter().any(|other| other == &id) { continue; }
                    if !seen.insert((path.to_string(), item.message.summary.uid)) { continue; }
                    for other in item.ids { if ids.insert(other.clone()) { pending.push_back(other); } }
                    messages.push(item.message);
                }
            }
        }
        messages.sort_by(|a, b| b.summary.date.cmp(&a.summary.date).then_with(|| b.summary.uid.cmp(&a.summary.uid)));
        Ok(messages)
    }).await
}

/// Decode a header value (lenient RFC 2047, see `fuu_parser::headers`).
pub fn decode_header(raw: &[u8]) -> String {
    fuu_parser::headers::decode_header(raw)
}

fn summary_from_fetch(fetch: &Fetch) -> Option<MessageSummary> {
    let uid = fetch.uid?;
    let envelope = fetch.envelope();
    let subject = envelope.and_then(|e| e.subject.as_deref()).map(decode_header).unwrap_or_default();
    let from = envelope.and_then(|e| e.from.as_ref()).and_then(|list| list.first());
    let from_name = from.and_then(|a| a.name.as_deref()).map(decode_header).unwrap_or_default();
    let from_email = from
        .map(|a| {
            let mailbox = a.mailbox.as_deref().map(String::from_utf8_lossy).unwrap_or_default();
            let host = a.host.as_deref().map(String::from_utf8_lossy).unwrap_or_default();
            if host.is_empty() { mailbox.into_owned() } else { format!("{mailbox}@{host}") }
        })
        .unwrap_or_default();
    let flags: Vec<Flag<'_>> = fetch.flags().collect();
    Some(MessageSummary {
        uid,
        subject,
        from_name,
        from_email,
        date: fetch.internal_date().map(|d| d.timestamp()).unwrap_or_default(),
        seen: flags.contains(&Flag::Seen),
        answered: flags.contains(&Flag::Answered),
        flagged: flags.contains(&Flag::Flagged),
        attachment: fetch.bodystructure().is_some_and(has_attachment),
        message_id: envelope.and_then(|e| e.message_id.as_deref()).map(envelope_ids).and_then(|ids| ids.into_iter().next()).unwrap_or_default(),
        in_reply_to: envelope.and_then(|e| e.in_reply_to.as_deref()).map(envelope_ids).unwrap_or_default(),
    })
}

/// Whether a message structure holds a part the user would call an
/// attachment: a part marked `attachment`, an attached message, or a named
/// non-text part that is not shown inline (inline images of an HTML body are
/// not attachments).
pub fn has_attachment(structure: &BodyStructure<'_>) -> bool {
    let named = |params: &Option<Vec<(std::borrow::Cow<'_, str>, std::borrow::Cow<'_, str>)>>, key: &str| {
        params.iter().flatten().any(|(k, _)| k.eq_ignore_ascii_case(key) || k.to_ascii_lowercase().starts_with(&format!("{key}*")))
    };
    match structure {
        BodyStructure::Multipart { bodies, .. } => bodies.iter().any(has_attachment),
        BodyStructure::Message { .. } => true,
        BodyStructure::Basic { common, .. } | BodyStructure::Text { common, .. } => {
            let disposition = common.disposition.as_ref();
            if disposition.is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment")) {
                return true;
            }
            let inline = disposition.is_some_and(|d| d.ty.eq_ignore_ascii_case("inline"));
            let has_name = named(&common.ty.params, "name") || disposition.is_some_and(|d| named(&d.params, "filename"));
            matches!(structure, BodyStructure::Basic { .. }) && has_name && !inline
        }
    }
}

/// Where to create an Archive folder when the account has none: next to the
/// other special folders (`INBOX.Archive` on servers that keep everything
/// under INBOX), otherwise at the top level.
pub fn archive_path(folders: &[Folder]) -> String {
    let sibling = folders
        .iter()
        .filter(|f| matches!(f.role, FolderRole::Trash | FolderRole::Sent | FolderRole::Drafts | FolderRole::Junk))
        .find_map(|f| f.path.rfind(['.', '/']).map(|i| f.path[..=i].to_owned()));
    format!("{}Archive", sibling.unwrap_or_default())
}

/// Create (and subscribe to) a folder.
pub async fn create_folder(session: &mut ImapSession, path: &str) -> Result<(), ImapError> {
    timed(COMMAND_TIMEOUT, async {
        session.create(path).await.map_err(protocol)?;
        // Some clients only show subscribed folders; failure here is harmless.
        let _ = session.subscribe(path).await;
        Ok(())
    })
    .await
}

/// Fetch the newest `limit` summaries of a folder. Uses EXAMINE (read-only), so
/// nothing is marked as read.
pub async fn fetch_summaries(session: &mut ImapSession, path: &str, limit: u32) -> Result<FolderPage, ImapError> {
    timed(COMMAND_TIMEOUT, async {
        let mailbox = session.examine(path).await.map_err(protocol)?;
        let mut page = FolderPage { uid_validity: mailbox.uid_validity, exists: mailbox.exists, messages: Vec::new() };
        if mailbox.exists == 0 {
            return Ok(page);
        }
        let start = mailbox.exists.saturating_sub(limit.max(1)) + 1;
        let fetches: Vec<Fetch> = session
            .fetch(format!("{start}:*"), "(UID FLAGS INTERNALDATE ENVELOPE BODYSTRUCTURE)")
            .await
            .map_err(protocol)?
            .try_collect()
            .await
            .map_err(protocol)?;
        page.messages = fetches.iter().filter_map(summary_from_fetch).collect();
        page.messages.sort_by(|a, b| b.date.cmp(&a.date).then(b.uid.cmp(&a.uid)));
        Ok(page)
    })
    .await
}


/// Fetch the full raw message (without setting \\Seen), then mark it as read.
/// Returns the folder's UIDVALIDITY with the bytes.
pub async fn fetch_body(session: &mut ImapSession, path: &str, uid: u32) -> Result<(u32, Vec<u8>), ImapError> {
    timed(COMMAND_TIMEOUT, async {
        let mailbox = session.select(path).await.map_err(protocol)?;
        let fetches: Vec<Fetch> = session
            .uid_fetch(uid.to_string(), "(UID BODY.PEEK[])")
            .await
            .map_err(protocol)?
            .try_collect()
            .await
            .map_err(protocol)?;
        let raw = fetches
            .iter()
            .find(|f| f.uid == Some(uid))
            .or(fetches.first())
            .and_then(|f| f.body())
            .map(<[u8]>::to_vec)
            .ok_or_else(|| ImapError::Protocol(tr!("Message UID {0} not found", uid)))?;
        let _: Vec<Fetch> = session
            .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Seen)")
            .await
            .map_err(protocol)?
            .try_collect()
            .await
            .map_err(protocol)?;
        Ok((mailbox.uid_validity.unwrap_or_default(), raw))
    })
    .await
}

/// Move a message to another folder: UID MOVE when supported, otherwise
/// COPY + \\Deleted + (UID) EXPUNGE.
pub async fn move_message(session: &mut ImapSession, from: &str, uid: u32, to: &str) -> Result<(), ImapError> {
    timed(COMMAND_TIMEOUT, async {
        let capabilities = session.capabilities().await.map_err(protocol)?;
        let can_move = capabilities.has_str("MOVE");
        let uidplus = capabilities.has_str("UIDPLUS");
        drop(capabilities);
        session.select(from).await.map_err(protocol)?;
        if can_move {
            return session.uid_mv(uid.to_string(), to).await.map_err(protocol);
        }
        session.uid_copy(uid.to_string(), to).await.map_err(protocol)?;
        let _: Vec<Fetch> = session
            .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Deleted)")
            .await
            .map_err(protocol)?
            .try_collect()
            .await
            .map_err(protocol)?;
        if uidplus {
            let _: Vec<_> = session.uid_expunge(uid.to_string()).await.map_err(protocol)?.try_collect().await.map_err(protocol)?;
        } else {
            let _: Vec<_> = session.expunge().await.map_err(protocol)?.try_collect().await.map_err(protocol)?;
        }
        Ok(())
    })
    .await
}

/// Append a sent message to a folder, already marked as read.
pub async fn append_message(session: &mut ImapSession, path: &str, raw: &[u8]) -> Result<(), ImapError> {
    timed(COMMAND_TIMEOUT, async { session.append(path, Some("(\\Seen)"), None, raw).await.map_err(protocol) }).await
}

/// Mark a message as answered.
pub async fn mark_answered(session: &mut ImapSession, path: &str, uid: u32) -> Result<(), ImapError> {
    timed(COMMAND_TIMEOUT, async {
        session.select(path).await.map_err(protocol)?;
        let _: Vec<Fetch> = session
            .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Answered)")
            .await
            .map_err(protocol)?
            .try_collect()
            .await
            .map_err(protocol)?;
        Ok(())
    })
    .await
}

/// Whether the server supports IDLE (RFC 2177).
pub async fn supports_idle(session: &mut ImapSession) -> Result<bool, ImapError> {
    timed(COMMAND_TIMEOUT, async { session.capabilities().await.map(|c| c.has_str("IDLE")).map_err(protocol) }).await
}

/// Open a folder read-only and return its (EXISTS, UIDNEXT): enough to notice
/// new or removed mail when polling a server without IDLE.
pub async fn examine_state(session: &mut ImapSession, path: &str) -> Result<(u32, Option<u32>), ImapError> {
    timed(COMMAND_TIMEOUT, async { session.examine(path).await.map(|m| (m.exists, m.uid_next)).map_err(protocol) }).await
}

/// How an IDLE round ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleOutcome {
    /// The server reported a change (new, removed or re-flagged mail).
    Changed,
    /// Nothing happened within the round; IDLE is re-issued.
    Quiet,
}

/// One IDLE round on the selected folder: wait up to `limit` for the server to
/// report a change, then end IDLE. Returns the session for the next round.
pub async fn idle_round(session: ImapSession, limit: Duration) -> Result<(ImapSession, IdleOutcome), ImapError> {
    use async_imap::extensions::idle::IdleResponse;
    let mut handle = session.idle();
    timed(COMMAND_TIMEOUT, async { handle.init().await.map_err(protocol) }).await?;
    let outcome = {
        // Keep the stop source alive: dropping it ends the wait at once.
        let (wait, _interrupt) = handle.wait_with_timeout(limit);
        match wait.await.map_err(protocol)? {
            IdleResponse::NewData(_) => IdleOutcome::Changed,
            IdleResponse::Timeout | IdleResponse::ManualInterrupt => IdleOutcome::Quiet,
        }
    };
    let session = timed(COMMAND_TIMEOUT, async { handle.done().await.map_err(protocol) }).await?;
    // Nothing reads the unsolicited responses; empty the queue so it never fills.
    while session.unsolicited_responses.try_recv().is_ok() {}
    Ok((session, outcome))
}

/// Gmail stores sent mail itself; appending would create duplicates.
pub fn saves_sent_automatically(imap_host: &str) -> bool {
    let host = imap_host.to_ascii_lowercase();
    host.ends_with("gmail.com") || host.ends_with("googlemail.com")
}

#[cfg(test)]
mod tests {
    #[test]
    fn conversation_ids_use_thread_headers_and_unfold_references() {
        let raw = b"Message-ID: <reply@example.org>\r\nIn-Reply-To: <previous@example.org>\r\nReferences: <root@example.org>\r\n <previous@example.org>\r\nSubject: Re: hello\r\n\r\n";
        assert_eq!(super::conversation_ids(raw), vec!["reply@example.org", "previous@example.org", "root@example.org", "previous@example.org"]);
    }

    #[test]
    fn conversation_ids_do_not_infer_threads_from_subjects() {
        let raw = b"Subject: Re: hello\r\nFrom: sender@example.org\r\n\r\n";
        assert!(super::conversation_ids(raw).is_empty());
    }

    #[test]
    fn envelope_ids_take_bracketed_tokens() {
        assert_eq!(super::envelope_ids(b"<a@x.org> <b@y.org>"), ["a@x.org", "b@y.org"]);
        assert_eq!(super::envelope_ids(b"bare@x.org"), ["bare@x.org"]);
        assert!(super::envelope_ids(b"").is_empty());
        assert!(super::envelope_ids(b"<>").is_empty());
    }

    #[test]
    fn a_lone_message_is_not_in_a_thread() {
        let summary = |id: &str, reply: &[&str], answered: bool| super::MessageSummary {
            uid: 1, subject: String::new(), from_name: String::new(), from_email: String::new(), date: 0,
            seen: true, answered, flagged: false, attachment: false,
            message_id: id.into(), in_reply_to: reply.iter().map(|s| s.to_string()).collect(),
        };
        let lone = summary("a@x", &[], false);
        let reply = summary("b@x", &["a@x"], false);
        assert!(!lone.in_thread(std::slice::from_ref(&lone)));
        // Replied to by another message on the page, or itself a reply.
        assert!(lone.in_thread(&[lone.clone(), reply.clone()]));
        assert!(reply.in_thread(std::slice::from_ref(&reply)));
        // Answered elsewhere (the reply is in Sent, not on this page).
        assert!(summary("c@x", &[], true).in_thread(&[]));
    }
    use super::*;

    fn structure(response: &str) -> bool {
        use async_imap::imap_proto::{AttributeValue, Response};
        let raw = format!("* 1 FETCH (BODYSTRUCTURE {response})\r\n");
        let (_, parsed) = Response::parse(raw.as_bytes()).unwrap_or_else(|e| panic!("{response}: {e:?}"));
        let Response::Fetch(_, attributes) = parsed else { panic!("not a fetch") };
        attributes
            .iter()
            .find_map(|a| match a {
                AttributeValue::BodyStructure(b) => Some(has_attachment(b)),
                _ => None,
            })
            .expect("has a body structure")
    }

    #[test]
    fn attachments_from_body_structure() {
        // Plain text only.
        assert!(!structure(r#"("TEXT" "PLAIN" ("CHARSET" "UTF-8") NIL NIL "7BIT" 12 1)"#));
        // Text + PDF marked as an attachment.
        assert!(structure(
            r#"(("TEXT" "PLAIN" ("CHARSET" "UTF-8") NIL NIL "7BIT" 12 1)("APPLICATION" "PDF" ("NAME" "a.pdf") NIL NIL "BASE64" 100 NIL ("ATTACHMENT" ("FILENAME" "a.pdf")) NIL) "MIXED")"#
        ));
        // HTML with an inline cid image: not an attachment.
        assert!(!structure(
            r#"(("TEXT" "HTML" ("CHARSET" "UTF-8") NIL NIL "7BIT" 40 2)("IMAGE" "PNG" ("NAME" "logo.png") "<logo>" NIL "BASE64" 100 NIL ("INLINE" ("FILENAME" "logo.png")) NIL) "RELATED")"#
        ));
        // A named part without a disposition (older mailers) counts.
        assert!(structure(
            r#"(("TEXT" "PLAIN" ("CHARSET" "ISO-2022-JP") NIL NIL "7BIT" 12 1)("APPLICATION" "OCTET-STREAM" ("NAME" "data.bin") NIL NIL "BASE64" 100) "MIXED")"#
        ));
    }

    fn folder(path: &str, role: FolderRole) -> Folder {
        Folder { path: path.into(), display: path.into(), role, selectable: true }
    }

    #[test]
    fn archive_goes_next_to_the_special_folders() {
        assert_eq!(archive_path(&[folder("INBOX", FolderRole::Inbox), folder("INBOX.Trash", FolderRole::Trash)]), "INBOX.Archive");
        assert_eq!(archive_path(&[folder("INBOX", FolderRole::Inbox), folder("Trash", FolderRole::Trash)]), "Archive");
        assert_eq!(archive_path(&[folder("INBOX", FolderRole::Inbox)]), "Archive");
    }

    #[test]
    fn decodes_encoded_words_including_iso_2022_jp() {
        assert_eq!(decode_header(b"=?UTF-8?B?44GT44KT44Gr44Gh44Gv?="), "こんにちは");
        // "テスト" in ISO-2022-JP, base64
        assert_eq!(decode_header(b"=?ISO-2022-JP?B?GyRCJUYlOSVIGyhC?="), "テスト");
        assert_eq!(decode_header(b"Re: =?UTF-8?Q?caf=C3=A9?= menu"), "Re: café menu");
        assert_eq!(decode_header(b"plain\r\n folded"), "plain folded");
        assert_eq!(decode_header("生のUTF-8".as_bytes()), "生のUTF-8");
    }

    #[test]
    fn folder_roles_from_attributes_and_names() {
        assert_eq!(folder_from_parts("INBOX", &[]).role, FolderRole::Inbox);
        assert_eq!(folder_from_parts("Whatever", &[NameAttribute::Sent]).role, FolderRole::Sent);
        assert_eq!(folder_from_parts("Deleted Items", &[]).role, FolderRole::Trash);
        // Gmail-style modified UTF-7 path for "[Gmail]/送信済みメール"
        let raw = utf7_imap::encode_utf7_imap("[Gmail]/送信済みメール".to_owned());
        assert!(raw.is_ascii() && raw.contains('&'), "{raw}");
        let f = folder_from_parts(&raw, &[]);
        assert_eq!(f.display, "[Gmail]/送信済みメール");
        assert_eq!(f.role, FolderRole::Sent);
        let noselect = folder_from_parts("[Gmail]", &[NameAttribute::NoSelect]);
        assert!(!noselect.selectable);
    }

    #[test]
    fn folders_sort_inbox_first() {
        let mut v = vec![
            folder_from_parts("Zeta", &[]),
            folder_from_parts("Trash", &[]),
            folder_from_parts("INBOX", &[]),
            folder_from_parts("Alpha", &[]),
            folder_from_parts("Sent", &[]),
        ];
        sort_folders(&mut v);
        let order: Vec<&str> = v.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(order, ["INBOX", "Sent", "Trash", "Alpha", "Zeta"]);
    }
}
