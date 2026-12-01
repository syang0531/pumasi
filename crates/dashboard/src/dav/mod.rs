//! WebDAV at `/dav` of `pumasi ui` (1.26): the file store as folders that
//! Windows Explorer, macOS Finder, Linux file managers, davfs2 and rclone
//! mount without other software.
//!
//! `/dav/` lists the datasets the caller may read (its own and those
//! shared with it); `/dav/NAME/...` are the files of a dataset's latest
//! version, folders being the paths between. Reads and writes go through
//! the S3 gateway's machinery ([`crate::s3`]): a write commits a new
//! version that replaces the version the gateway's previous write made,
//! so saving a file again and again does not pile up versions.
//!
//! Sign-in is HTTP Basic: the password is a Pumasi ticket (any user name),
//! or the user name is an S3 key id and the password its secret
//! (`pumasi s3 create-key`), which suits clients that limit password
//! length (Windows). Failed sign-ins count against the client's address
//! like the dashboard's.
//!
//! What a dataset cannot hold is kept by this process only, until it
//! restarts: empty folders (`MKCOL`, or a folder whose last file went),
//! locks (`LOCK`, which Finder and Explorer take before writing)
//! and properties clients set (`PROPPATCH`). macOS's `._*` and `.DS_Store`
//! files are taken and dropped.

mod dom;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
    routing::any,
};
use md5::{Digest as _, Md5};
use n0_future::StreamExt;
use pumasi_proto::{
    blobs,
    manage::AccessRole,
    msg::{AdminOp, AdminResponse},
    replica::S3Meta,
    s3 as sig,
};

use crate::{
    St,
    s3::{self, Change, Cred, Listing, S3Error, sigv4, xml::esc},
};
use dom::{DAV, Element};

/// How long a sign-in is believed before asking the control plane again
/// (an S3 key's credential lasts 5 minutes).
const LOGIN_TTL: Duration = Duration::from_secs(240);
/// How long an empty folder made with MKCOL stays without files.
const DIR_TTL: Duration = Duration::from_secs(24 * 3600);
/// The longest lock; clients refresh theirs.
const MAX_LOCK_SECS: u64 = 3600;
/// Largest XML request body.
const MAX_XML: usize = 1 << 20;
/// Most locks, empty folders and resources with properties kept.
const MAX_KEPT: usize = 100_000;

pub fn routes() -> Router<St> {
    Router::new()
        .route("/dav", any(handle))
        .route("/dav/", any(handle))
        .route("/dav/{*rest}", any(handle))
}

// -- state ---------------------------------------------------------------------

/// What a sign-in was made with, to make it again when the control plane
/// no longer knows its credential.
pub struct Login {
    user: String,
    pass: String,
}

struct Lock {
    token: String,
    ds: String,
    path: String,
    infinite: bool,
    exclusive: bool,
    /// The `<D:owner>` the client sent, written back as it was.
    owner: String,
    secs: u64,
    until: Instant,
}

type Key = (String, String);

#[derive(Default)]
pub struct Dav {
    logins: Mutex<HashMap<[u8; 32], (Cred, Instant)>>,
    /// Empty folders: (dataset, path) and when made.
    dirs: Mutex<HashMap<Key, Instant>>,
    locks: Mutex<Vec<Lock>>,
    /// Properties clients set, by resource: `{ns}name` to the element.
    props: Mutex<HashMap<Key, Props>>,
}

/// One resource's dead properties: (namespace, name) to the element.
type Props = BTreeMap<(String, String), String>;

fn under(path: &str, prefix: &str) -> bool {
    prefix.is_empty() || path == prefix || path.starts_with(&format!("{prefix}/"))
}

fn strictly_under(path: &str, prefix: &str) -> bool {
    path != prefix && under(path, prefix)
}

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(p, _)| p)
}

impl Dav {
    fn has_dir(&self, ds: &str, path: &str) -> bool {
        let mut d = self.dirs.lock().unwrap();
        d.retain(|_, at| at.elapsed() < DIR_TTL);
        d.contains_key(&(ds.to_string(), path.to_string()))
    }

    fn add_dir(&self, ds: &str, path: &str) {
        let mut d = self.dirs.lock().unwrap();
        if d.len() < MAX_KEPT {
            d.insert((ds.to_string(), path.to_string()), Instant::now());
        }
    }

    /// Empty folders at or under `prefix`, as paths relative to it.
    fn dirs_under(&self, ds: &str, prefix: &str) -> Vec<String> {
        let d = self.dirs.lock().unwrap();
        d.keys()
            .filter(|(k, p)| k == ds && under(p, prefix))
            .map(|(_, p)| rel(p, prefix).to_string())
            .collect()
    }

    fn remove_dirs_under(&self, ds: &str, prefix: &str) {
        self.dirs
            .lock()
            .unwrap()
            .retain(|(k, p), _| !(k == ds && under(p, prefix)));
    }

    fn props_of(&self, ds: &str, path: &str) -> BTreeMap<(String, String), String> {
        self.props
            .lock()
            .unwrap()
            .get(&(ds.to_string(), path.to_string()))
            .cloned()
            .unwrap_or_default()
    }

    fn remove_props_under(&self, ds: &str, prefix: &str) {
        self.props
            .lock()
            .unwrap()
            .retain(|(k, p), _| !(k == ds && under(p, prefix)));
    }

    /// Copies the properties at or under `from` to `to` (for COPY and MOVE).
    fn copy_props(&self, from: &Key, to: &Key) {
        let mut props = self.props.lock().unwrap();
        let found: Vec<(String, Props)> = props
            .iter()
            .filter(|((k, p), _)| *k == from.0 && under(p, &from.1))
            .map(|((_, p), v)| (rel(p, &from.1).to_string(), v.clone()))
            .collect();
        for (r, v) in found {
            props.insert((to.0.clone(), join(&to.1, &r)), v);
        }
    }

    fn live_locks(&self) -> std::sync::MutexGuard<'_, Vec<Lock>> {
        let mut l = self.locks.lock().unwrap();
        let now = Instant::now();
        l.retain(|x| x.until > now);
        l
    }
}

/// `path` relative to `prefix` (which it is under).
fn rel<'a>(path: &'a str, prefix: &str) -> &'a str {
    if prefix.is_empty() {
        path
    } else {
        path.strip_prefix(prefix)
            .map(|r| r.trim_start_matches('/'))
            .unwrap_or(path)
    }
}

fn join(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        _ => format!("{a}/{b}"),
    }
}

// -- errors --------------------------------------------------------------------

#[derive(Debug)]
struct DavError {
    status: StatusCode,
    msg: String,
    headers: Vec<(HeaderName, HeaderValue)>,
}

fn fail(status: StatusCode, msg: impl Into<String>) -> DavError {
    DavError {
        status,
        msg: msg.into(),
        headers: Vec::new(),
    }
}

impl From<S3Error> for DavError {
    fn from(e: S3Error) -> Self {
        let status = match e.code {
            "QuotaExceeded" => StatusCode::INSUFFICIENT_STORAGE,
            "OperationAborted" => StatusCode::CONFLICT,
            "InvalidArgument" if e.msg.contains("folder") => StatusCode::CONFLICT,
            "InvalidBucketName" => StatusCode::FORBIDDEN,
            "NoSuchBucket" | "NoSuchKey" => StatusCode::NOT_FOUND,
            _ => e.status(),
        };
        fail(status, e.msg)
    }
}

impl IntoResponse for DavError {
    fn into_response(self) -> Response {
        let mut r = (
            self.status,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            format!("{}\n", self.msg),
        )
            .into_response();
        for (k, v) in self.headers {
            r.headers_mut().insert(k, v);
        }
        r
    }
}

type DResult<T> = Result<T, DavError>;

// -- signing in ------------------------------------------------------------------

fn challenge(msg: &str) -> DavError {
    let mut e = fail(StatusCode::UNAUTHORIZED, msg);
    e.headers.push((
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"Pumasi\", charset=\"UTF-8\""),
    ));
    e
}

fn login_key(user: &str, pass: &str) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("pumasi dav login v1");
    h.update(user.as_bytes());
    h.update(&[0]);
    h.update(pass.as_bytes());
    *h.finalize().as_bytes()
}

/// The user name and password of an `Authorization` header (a bearer
/// ticket is a password without a user).
fn credentials(headers: &HeaderMap) -> Option<(String, String)> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    if let Some(b) = v.strip_prefix("Basic ") {
        let raw = data_encoding::BASE64.decode(b.trim().as_bytes()).ok()?;
        let text = String::from_utf8(raw).ok()?;
        let (u, p) = text.split_once(':')?;
        return Some((u.to_string(), p.to_string()));
    }
    v.strip_prefix("Bearer ")
        .map(|t| (String::new(), t.trim().to_string()))
}

/// Signs in with a ticket or an S3 key: the credential the request acts
/// with, or why not (`Err(true)` for wrong credentials).
async fn login(st: &St, login: Arc<Login>) -> Result<Cred, (bool, String)> {
    let key = login_key(&login.user, &login.pass);
    let short = data_encoding::HEXLOWER.encode(&key[..8]);
    if let Ok(t) = crate::auth::parse_ticket(st, &login.pass) {
        return match crate::auth::identify(st, t.secret).await {
            Ok(ident) => Ok(Cred::dav(
                format!("dav:{short}"),
                ident.secret,
                ident.name,
                ident.role,
                login,
            )),
            Err(e) => {
                let msg = format!("{e:#}");
                Err((crate::auth::is_bad_credentials(&msg), msg))
            }
        };
    }
    if login.user.is_empty() {
        return Err((
            true,
            "sign in with a Pumasi ticket as the password, or an S3 key id and its secret".into(),
        ));
    }
    // An S3 key: sign a string of our own with the secret the client gave,
    // and let the control plane check the signature as for any request.
    let now = jiff::Timestamp::now();
    let date = now.strftime("%Y%m%d").to_string();
    let amz = now.strftime("%Y%m%dT%H%M%SZ").to_string();
    let region = "us-east-1";
    let sts = format!(
        "AWS4-HMAC-SHA256\n{amz}\n{date}/{region}/s3/aws4_request\n{}",
        sig::sha256_hex(b"pumasi webdav sign-in")
    );
    let signature = sig::sign(&sig::signing_key(&login.pass, &date, region), &sts);
    let resp = st
        .backend
        .call(
            st.backend.own_secret(),
            AdminOp::S3Auth {
                key: login.user.clone(),
                string_to_sign: sts,
                signature,
                expires: None,
            },
        )
        .await;
    match resp {
        Ok(AdminResponse::S3Auth {
            token, name, role, ..
        }) => Ok(Cred::dav(format!("dav:{short}"), token, name, role, login)),
        Ok(_) => Err((false, "unexpected response".into())),
        Err(e) => {
            let msg = format!("{e:#}");
            let bad = msg.contains("InvalidAccessKeyId")
                || msg.contains("SignatureDoesNotMatch")
                || msg.contains("AccessDenied")
                || crate::auth::is_bad_credentials(&msg);
            Err((bad, msg))
        }
    }
}

/// Signs in again (the control plane no longer knows the credential).
pub(crate) async fn relogin(st: &St, l: &Arc<Login>) -> Result<Cred, S3Error> {
    let key = login_key(&l.user, &l.pass);
    st.dav.logins.lock().unwrap().remove(&key);
    match login(st, l.clone()).await {
        Ok(c) => {
            st.dav
                .logins
                .lock()
                .unwrap()
                .insert(key, (c.clone(), Instant::now()));
            Ok(c)
        }
        Err((_, msg)) => Err(s3::err("AccessDenied", msg)),
    }
}

async fn sign_in(st: &St, parts: &Parts) -> DResult<Cred> {
    let Some((user, pass)) = credentials(&parts.headers) else {
        return Err(challenge(
            "sign in: any user name and a Pumasi ticket as the password, or an S3 key id and its secret",
        ));
    };
    let key = login_key(&user, &pass);
    {
        let mut logins = st.dav.logins.lock().unwrap();
        if let Some((c, at)) = logins.get(&key)
            && at.elapsed() < LOGIN_TTL
        {
            return Ok(c.clone());
        }
        if logins.len() >= 4096 {
            logins.retain(|_, (_, at)| at.elapsed() < LOGIN_TTL);
        }
    }
    let ip = st.limiter.client_ip(parts);
    if let Err(r) = st.limiter.check(ip) {
        let mut e = fail(
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed sign-ins; wait a while",
        );
        if let Some(v) = r.headers().get(header::RETRY_AFTER) {
            e.headers.push((header::RETRY_AFTER, v.clone()));
        }
        return Err(e);
    }
    match login(st, Arc::new(Login { user, pass })).await {
        Ok(c) => {
            st.dav
                .logins
                .lock()
                .unwrap()
                .insert(key, (c.clone(), Instant::now()));
            Ok(c)
        }
        Err((true, msg)) => {
            st.limiter.failed(ip);
            Err(challenge(&msg))
        }
        Err((false, msg)) => Err(fail(crate::pages::status_for(&msg), msg)),
    }
}

// -- paths -----------------------------------------------------------------------

/// A place under `/dav`: the root (`ds` empty), a dataset (`path` empty),
/// or a path inside one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    ds: String,
    path: String,
}

impl Target {
    fn is_root(&self) -> bool {
        self.ds.is_empty()
    }

    fn key(&self) -> Key {
        (self.ds.clone(), self.path.clone())
    }

    fn parent(&self) -> Target {
        if self.path.is_empty() {
            Target {
                ds: String::new(),
                path: String::new(),
            }
        } else {
            Target {
                ds: self.ds.clone(),
                path: parent_of(&self.path).to_string(),
            }
        }
    }

    fn name(&self) -> &str {
        if self.path.is_empty() {
            if self.ds.is_empty() { "dav" } else { &self.ds }
        } else {
            self.path.rsplit('/').next().unwrap_or("")
        }
    }

    fn href(&self, coll: bool) -> String {
        let mut out = String::from("/dav/");
        if !self.ds.is_empty() {
            out.push_str(&enc(&self.ds));
            for seg in self.path.split('/').filter(|s| !s.is_empty()) {
                out.push('/');
                out.push_str(&enc(seg));
            }
            if coll {
                out.push('/');
            }
        }
        out
    }

    fn child(&self, name: &str) -> Target {
        if self.ds.is_empty() {
            Target {
                ds: name.to_string(),
                path: String::new(),
            }
        } else {
            Target {
                ds: self.ds.clone(),
                path: join(&self.path, name),
            }
        }
    }
}

/// Percent-encodes one path segment.
fn enc(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn parse_target(path: &str) -> DResult<Target> {
    let rest = path.strip_prefix("/dav").unwrap_or(path);
    let mut segs = Vec::new();
    for raw in rest.split('/').filter(|s| !s.is_empty()) {
        let s = sigv4::decode(raw);
        if s == "." || s == ".." || s.contains('\0') || s.contains('/') || s.contains('\\') {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                format!("{s:?} cannot be part of a path"),
            ));
        }
        segs.push(s);
    }
    let mut it = segs.into_iter();
    let ds = it.next().unwrap_or_default();
    Ok(Target {
        ds,
        path: it.collect::<Vec<_>>().join("/"),
    })
}

/// The path of a `Destination` header (an absolute URL or a path).
fn destination(headers: &HeaderMap) -> DResult<Target> {
    let d = headers
        .get("destination")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "a Destination header is needed"))?;
    let path = match d.find("://") {
        Some(i) => {
            let after = &d[i + 3..];
            after.find('/').map_or("/", |j| &after[j..])
        }
        None => d,
    };
    let path = path.split(['?', '#']).next().unwrap_or("");
    if !(path == "/dav" || path.starts_with("/dav/")) {
        return Err(fail(
            StatusCode::BAD_GATEWAY,
            "the destination is not under /dav on this server",
        ));
    }
    parse_target(path)
}

/// macOS's resource forks and folder settings, which datasets do not keep.
fn is_junk(name: &str) -> bool {
    name.starts_with("._") || name == ".DS_Store"
}

// -- resources -------------------------------------------------------------------

enum Kind {
    Root,
    Dataset,
    Dir,
    File(usize),
    Missing,
}

struct Res {
    t: Target,
    kind: Kind,
    l: Option<Arc<Listing>>,
}

impl Res {
    fn exists(&self) -> bool {
        !matches!(self.kind, Kind::Missing)
    }

    fn is_coll(&self) -> bool {
        matches!(self.kind, Kind::Root | Kind::Dataset | Kind::Dir)
    }

    fn file(&self) -> Option<&s3::Obj> {
        match self.kind {
            Kind::File(i) => self.l.as_ref().map(|l| &l.objects[i]),
            _ => None,
        }
    }

    fn etag(&self) -> Option<String> {
        self.file().map(|o| format!("\"{}\"", o.etag()))
    }
}

async fn resolve(st: &St, cred: &mut Cred, t: &Target, fresh: bool) -> DResult<Res> {
    if t.is_root() {
        return Ok(Res {
            t: t.clone(),
            kind: Kind::Root,
            l: None,
        });
    }
    if pumasi_proto::store::validate_dataset_name(&t.ds).is_err() {
        return Ok(Res {
            t: t.clone(),
            kind: Kind::Missing,
            l: None,
        });
    }
    let l = s3::listing(st, cred, &t.ds, fresh).await?;
    let Some(l) = l else {
        return Ok(Res {
            t: t.clone(),
            kind: Kind::Missing,
            l: None,
        });
    };
    let kind = if t.path.is_empty() {
        Kind::Dataset
    } else if let Ok(i) = l.objects.binary_search_by(|o| o.key.as_str().cmp(&t.path)) {
        Kind::File(i)
    } else {
        let dir = format!("{}/", t.path);
        let real = l
            .objects
            .get(l.objects.partition_point(|o| o.key.as_str() < dir.as_str()))
            .is_some_and(|o| o.key.starts_with(&dir));
        if real || st.dav.has_dir(&t.ds, &t.path) {
            Kind::Dir
        } else {
            Kind::Missing
        }
    };
    Ok(Res {
        t: t.clone(),
        kind,
        l: Some(l),
    })
}

/// What PROPFIND says about a resource.
struct Entry {
    t: Target,
    coll: bool,
    size: u64,
    modified: u64,
    etag: Option<String>,
    content_type: Option<String>,
}

fn guess_type(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("txt" | "log" | "md") => "text/plain",
        Some("csv") => "text/csv",
        Some("json") => "application/json",
        Some("html" | "htm") => "text/html",
        Some("xml") => "application/xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("zip") => "application/zip",
        Some("gz" | "tgz") => "application/gzip",
        Some("tar") => "application/x-tar",
        Some("wasm") => "application/wasm",
        Some("mp4") => "video/mp4",
        _ => "application/octet-stream",
    }
}

fn file_entry(l: &Listing, o: &s3::Obj, t: Target) -> Entry {
    Entry {
        coll: false,
        size: o.size,
        modified: l.modified(o),
        etag: Some(format!("\"{}\"", o.etag())),
        content_type: Some(
            o.meta
                .as_ref()
                .and_then(|m| m.content_type.clone())
                .unwrap_or_else(|| guess_type(t.name()).to_string()),
        ),
        t,
    }
}

fn coll_entry(t: Target, modified: u64) -> Entry {
    Entry {
        t,
        coll: true,
        size: 0,
        modified,
        etag: None,
        content_type: None,
    }
}

/// The datasets the caller may read: name and when its latest version
/// was made.
async fn datasets(st: &St, cred: &mut Cred) -> DResult<Vec<(String, u64)>> {
    let AdminResponse::Datasets(ds) = s3::call(st, cred, AdminOp::StoreList { name: None }).await?
    else {
        return Err(fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unexpected response",
        ));
    };
    Ok(ds.into_iter().map(|d| (d.name, d.created_unix)).collect())
}

/// A resource and, with `children`, what is in it.
async fn entries(st: &St, cred: &mut Cred, r: &Res, children: bool) -> DResult<Vec<Entry>> {
    let mut out = Vec::new();
    match &r.kind {
        Kind::Missing => {}
        Kind::Root => {
            out.push(coll_entry(r.t.clone(), s3::now_unix()));
            if children {
                for (name, created) in datasets(st, cred).await? {
                    out.push(coll_entry(r.t.child(&name), created));
                }
            }
        }
        Kind::File(_) => {
            let l = r.l.as_ref().expect("a file has a listing");
            out.push(file_entry(l, r.file().expect("a file"), r.t.clone()));
        }
        Kind::Dataset | Kind::Dir => {
            let l = r.l.as_ref().expect("a folder has a listing");
            out.push(coll_entry(r.t.clone(), l.created_unix));
            if children {
                let prefix = if r.t.path.is_empty() {
                    String::new()
                } else {
                    format!("{}/", r.t.path)
                };
                let mut dirs: BTreeSet<String> = BTreeSet::new();
                let start = l
                    .objects
                    .partition_point(|o| o.key.as_str() < prefix.as_str());
                for o in l.objects[start..]
                    .iter()
                    .take_while(|o| o.key.starts_with(&prefix))
                {
                    let rest = &o.key[prefix.len()..];
                    match rest.split_once('/') {
                        Some((d, _)) => {
                            dirs.insert(d.to_string());
                        }
                        None => out.push(file_entry(l, o, r.t.child(rest))),
                    }
                }
                for d in st.dav.dirs_under(&r.t.ds, &r.t.path) {
                    if !d.is_empty() && !d.contains('/') {
                        dirs.insert(d);
                    }
                }
                for d in dirs {
                    out.push(coll_entry(r.t.child(&d), l.created_unix));
                }
            }
        }
    }
    Ok(out)
}

// -- locks and conditions ----------------------------------------------------------

/// One condition of an `If` header list.
#[derive(Debug, Clone, PartialEq)]
enum Cond {
    Token(String),
    Etag(String),
}

/// An `If` header: lists of (negated, condition), each for a resource
/// (`None`: the request's).
#[derive(Debug, Default)]
struct IfHeader {
    lists: Vec<(Option<String>, Vec<Term>)>,
}

/// A condition, negated or not.
type Term = (bool, Cond);

impl IfHeader {
    fn parse(s: &str) -> DResult<Self> {
        let bad = || fail(StatusCode::BAD_REQUEST, "malformed If header");
        let mut out = IfHeader::default();
        let mut tag: Option<String> = None;
        let mut rest = s.trim();
        while !rest.is_empty() {
            if let Some(r) = rest.strip_prefix('<') {
                let end = r.find('>').ok_or_else(bad)?;
                tag = Some(r[..end].to_string());
                rest = r[end + 1..].trim_start();
                continue;
            }
            let r = rest.strip_prefix('(').ok_or_else(bad)?;
            let end = r.find(')').ok_or_else(bad)?;
            let mut inner = r[..end].trim();
            rest = r[end + 1..].trim_start();
            let mut conds = Vec::new();
            while !inner.is_empty() {
                let mut not = false;
                if let Some(x) = inner.strip_prefix("Not") {
                    not = true;
                    inner = x.trim_start();
                }
                if let Some(x) = inner.strip_prefix('<') {
                    let e = x.find('>').ok_or_else(bad)?;
                    conds.push((not, Cond::Token(x[..e].to_string())));
                    inner = x[e + 1..].trim_start();
                } else if let Some(x) = inner.strip_prefix('[') {
                    let e = x.find(']').ok_or_else(bad)?;
                    conds.push((not, Cond::Etag(x[..e].to_string())));
                    inner = x[e + 1..].trim_start();
                } else {
                    return Err(bad());
                }
            }
            if conds.is_empty() {
                return Err(bad());
            }
            out.lists.push((tag.clone(), conds));
        }
        Ok(out)
    }

    /// The lock tokens the header submits.
    fn tokens(&self) -> HashSet<String> {
        self.lists
            .iter()
            .flat_map(|(_, c)| c.iter())
            .filter_map(|(_, c)| match c {
                Cond::Token(t) if t != "DAV:no-lock" => Some(t.clone()),
                _ => None,
            })
            .collect()
    }
}

fn etag_eq(a: &str, b: &str) -> bool {
    a.trim_start_matches("W/") == b.trim_start_matches("W/")
}

/// The request's conditions and lock tokens. `Err` 412 when the `If`
/// header's conditions all fail.
async fn conditions(st: &St, cred: &mut Cred, parts: &Parts, r: &Res) -> DResult<HashSet<String>> {
    let Some(h) = parts.headers.get("if").and_then(|v| v.to_str().ok()) else {
        return Ok(HashSet::new());
    };
    let ifh = IfHeader::parse(h)?;
    let mut any = false;
    for (tag, conds) in &ifh.lists {
        let other;
        let res = match tag {
            Some(url) => {
                let path = match url.find("://") {
                    Some(i) => {
                        let after = &url[i + 3..];
                        after.find('/').map_or("/", |j| &after[j..])
                    }
                    None => url.as_str(),
                };
                other = resolve(st, cred, &parse_target(path)?, false).await?;
                &other
            }
            None => r,
        };
        let etag = res.etag();
        let tokens: Vec<String> = covering(st, &res.t).into_iter().map(|(t, _)| t).collect();
        let ok = conds.iter().all(|(not, c)| {
            let m = match c {
                Cond::Token(t) => tokens.contains(t),
                Cond::Etag(e) => etag.as_deref().is_some_and(|x| etag_eq(x, e)),
            };
            m != *not
        });
        if ok {
            any = true;
            break;
        }
    }
    if !any {
        return Err(fail(
            StatusCode::PRECONDITION_FAILED,
            "the If header's conditions do not hold",
        ));
    }
    Ok(ifh.tokens())
}

/// The locks on a resource: its own and those of folders above it that
/// reach down. (token, exclusive)
fn covering(st: &St, t: &Target) -> Vec<(String, bool)> {
    if t.is_root() {
        return vec![];
    }
    st.dav
        .live_locks()
        .iter()
        .filter(|l| l.ds == t.ds && (l.path == t.path || (l.infinite && under(&t.path, &l.path))))
        .map(|l| (l.token.clone(), l.exclusive))
        .collect()
}

/// Refuses a change to `t` (with `members`, everything under it too; with
/// `parent`, the folder it is added to or removed from) unless every lock
/// on it is submitted.
fn check_locks(
    st: &St,
    t: &Target,
    tokens: &HashSet<String>,
    members: bool,
    parent: bool,
) -> DResult<()> {
    if t.is_root() {
        return Ok(());
    }
    let p = t.parent();
    let locks = st.dav.live_locks();
    for l in locks.iter().filter(|l| l.ds == t.ds) {
        let applies = l.path == t.path
            || (l.infinite && under(&t.path, &l.path))
            || (members && strictly_under(&l.path, &t.path))
            || (members && t.path.is_empty())
            || (parent && !p.is_root() && l.path == p.path);
        if applies && !tokens.contains(&l.token) {
            let mut e = fail(StatusCode::LOCKED, format!("{} is locked", t.href(false)));
            e.headers.push((
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ));
            return Err(e);
        }
    }
    Ok(())
}

/// A folder stays when the last thing in it goes, as on a disk.
fn keep_parent(st: &St, t: &Target) {
    let p = parent_of(&t.path);
    if !t.path.is_empty() && !p.is_empty() {
        st.dav.add_dir(&t.ds, p);
    }
}

fn remove_locks_under(st: &St, t: &Target) {
    st.dav
        .locks
        .lock()
        .unwrap()
        .retain(|l| !(l.ds == t.ds && under(&l.path, &t.path)));
}

fn activelock(l: &Lock) -> String {
    let left = l.until.saturating_duration_since(Instant::now()).as_secs();
    format!(
        "<D:activelock><D:locktype><D:write/></D:locktype><D:lockscope><D:{}/></D:lockscope>\
<D:depth>{}</D:depth>{}<D:timeout>Second-{}</D:timeout>\
<D:locktoken><D:href>{}</D:href></D:locktoken>\
<D:lockroot><D:href>{}</D:href></D:lockroot></D:activelock>",
        if l.exclusive { "exclusive" } else { "shared" },
        if l.infinite { "infinity" } else { "0" },
        l.owner,
        left.max(1),
        esc(&l.token),
        esc(&Target {
            ds: l.ds.clone(),
            path: l.path.clone()
        }
        .href(false)),
    )
}

fn lockdiscovery(st: &St, t: &Target) -> String {
    if t.is_root() {
        return String::new();
    }
    st.dav
        .live_locks()
        .iter()
        .filter(|l| l.ds == t.ds && (l.path == t.path || (l.infinite && under(&t.path, &l.path))))
        .map(activelock)
        .collect()
}

// -- dispatch ----------------------------------------------------------------------

async fn handle(State(st): State<St>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let head = parts.method == Method::HEAD;
    let mut resp = match serve(&st, &parts, body).await {
        Ok(r) => r,
        Err(e) => {
            if e.status.is_server_error() {
                tracing::warn!("dav {} {}: {}", parts.method, parts.uri.path(), e.msg);
            }
            e.into_response()
        }
    };
    if head {
        let len = resp.headers().get(header::CONTENT_LENGTH).cloned();
        *resp.body_mut() = Body::empty();
        if let Some(len) = len {
            resp.headers_mut().insert(header::CONTENT_LENGTH, len);
        }
    }
    tracing::debug!(
        "dav {} {} depth={} -> {}",
        parts.method,
        parts.uri.path(),
        parts
            .headers
            .get("depth")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("-"),
        resp.status().as_u16()
    );
    let h = resp.headers_mut();
    h.insert(header::SERVER, HeaderValue::from_static("pumasi"));
    h.insert("dav", HeaderValue::from_static("1, 2"));
    resp
}

const ALLOW: &str =
    "OPTIONS, GET, HEAD, PUT, DELETE, MKCOL, COPY, MOVE, PROPFIND, PROPPATCH, LOCK, UNLOCK";

async fn serve(st: &St, parts: &Parts, body: Body) -> DResult<Response> {
    let method = parts.method.as_str();
    if method == "OPTIONS" {
        return Ok((
            StatusCode::OK,
            [
                (header::ALLOW, ALLOW),
                (HeaderName::from_static("ms-author-via"), "DAV"),
            ],
        )
            .into_response());
    }
    let mut cred = sign_in(st, parts).await?;
    let t = parse_target(parts.uri.path())?;
    let reads = matches!(method, "GET" | "HEAD" | "PROPFIND");
    if !reads && cred.role == AccessRole::Viewer {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "this ticket is a viewer ticket, which cannot write",
        ));
    }
    let cred = &mut cred;
    match method {
        "GET" | "HEAD" => get(st, cred, parts, &t).await,
        "PROPFIND" => propfind(st, cred, parts, &t, body).await,
        "PUT" => put(st, cred, parts, &t, body).await,
        "DELETE" => delete(st, cred, parts, &t).await,
        "MKCOL" => mkcol(st, cred, parts, &t, body).await,
        "COPY" => copy_move(st, cred, parts, &t, false).await,
        "MOVE" => copy_move(st, cred, parts, &t, true).await,
        "PROPPATCH" => proppatch(st, cred, parts, &t, body).await,
        "LOCK" => lock(st, cred, parts, &t, body).await,
        "UNLOCK" => unlock(st, cred, parts, &t).await,
        _ => Err(fail(
            StatusCode::METHOD_NOT_ALLOWED,
            format!("{method} is not a WebDAV method this server offers"),
        )),
    }
}

async fn read_xml(body: Body) -> DResult<Option<Element>> {
    let b = axum::body::to_bytes(body, MAX_XML)
        .await
        .map_err(|_| fail(StatusCode::PAYLOAD_TOO_LARGE, "the XML body is too large"))?;
    if b.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let text = std::str::from_utf8(&b)
        .map_err(|_| fail(StatusCode::BAD_REQUEST, "the body is not UTF-8"))?;
    dom::parse(text)
        .map(Some)
        .map_err(|e| fail(StatusCode::BAD_REQUEST, e))
}

fn multistatus(body: String) -> Response {
    (
        StatusCode::MULTI_STATUS,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:multistatus xmlns:D=\"DAV:\">{body}</D:multistatus>"),
    )
        .into_response()
}

fn status_line(s: StatusCode) -> String {
    format!(
        "HTTP/1.1 {} {}",
        s.as_u16(),
        s.canonical_reason().unwrap_or("")
    )
}

// -- reading -------------------------------------------------------------------------

async fn get(st: &St, cred: &mut Cred, parts: &Parts, t: &Target) -> DResult<Response> {
    let r = resolve(st, cred, t, false).await?;
    if r.is_coll() {
        return index_page(st, cred, &r).await;
    }
    let (Some(l), Some(o)) = (r.l.as_ref(), r.file()) else {
        return Err(fail(StatusCode::NOT_FOUND, format!("no {}", t.href(false))));
    };
    let etag = format!("\"{}\"", o.etag());
    let modified = l.modified(o);
    let hdr = |n: &str| parts.headers.get(n).and_then(|v| v.to_str().ok());
    if let Some(m) = hdr("if-match")
        && !s3::etag_matches(m, &o.etag())
    {
        return Err(fail(
            StatusCode::PRECONDITION_FAILED,
            "If-Match does not match",
        ));
    }
    let mut h = HeaderMap::new();
    h.insert(header::ETAG, s3::header_value(&etag).unwrap());
    h.insert(
        header::LAST_MODIFIED,
        s3::header_value(&s3::http_date(modified)).unwrap(),
    );
    if let Some(m) = hdr("if-none-match")
        && s3::etag_matches(m, &o.etag())
    {
        return Ok((StatusCode::NOT_MODIFIED, h).into_response());
    }
    let range = s3::parse_range(hdr("range"), o.size)?;
    let (start, end) = range.unwrap_or((0, o.size));
    let ctype = o
        .meta
        .as_ref()
        .and_then(|m| m.content_type.clone())
        .unwrap_or_else(|| guess_type(t.name()).to_string());
    if let Some(v) = s3::header_value(&ctype) {
        h.insert(header::CONTENT_TYPE, v);
    }
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(end - start));
    // Other people's files: never run them on the dashboard's origin.
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    let status = if range.is_some() {
        h.insert(
            header::CONTENT_RANGE,
            s3::header_value(&format!(
                "bytes {start}-{}/{}",
                end.saturating_sub(1),
                o.size
            ))
            .unwrap(),
        );
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    if parts.method == Method::HEAD || end == start {
        return Ok((status, h, Body::empty()).into_response());
    }
    let cache = st.s3.cache().await?;
    let hash = blobs::to_hash(&o.hash);
    let hold = cache.hold(hash).await;
    let complete = matches!(
        cache.store.blobs().status(hash).await,
        Ok(blobs::BlobStatus::Complete { .. })
    );
    if !complete {
        let client = st
            .backend
            .client(cred.token)
            .await
            .map_err(|e| fail(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")))?;
        let wanted = range.map(|(s, e)| s..e);
        client
            .fetch_dataset_files(&cache.store, &l.name, l.version, &[(o.index, wanted)])
            .await
            .map_err(s3::from_cp)?;
    }
    let stream = cache
        .store
        .blobs()
        .export_ranges(hash, start..end)
        .stream()
        .filter_map(move |item| {
            let _ = &hold;
            s3::clip(item, start, end)
        });
    Ok((status, h, Body::from_stream(stream)).into_response())
}

/// A folder in a browser: a plain list of links.
async fn index_page(st: &St, cred: &mut Cred, r: &Res) -> DResult<Response> {
    let list = entries(st, cred, r, true).await?;
    let mut html = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>{0}</title><h1>{0}</h1><ul>",
        esc(&r.t.href(true))
    );
    if !r.t.is_root() {
        html.push_str(&format!(
            "<li><a href=\"{}\">..</a></li>",
            esc(&r.t.parent().href(true))
        ));
    }
    for e in list.iter().skip(1) {
        html.push_str(&format!(
            "<li><a href=\"{}\">{}{}</a></li>",
            esc(&e.t.href(e.coll)),
            esc(e.t.name()),
            if e.coll { "/" } else { "" }
        ));
    }
    html.push_str("</ul>");
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response())
}

/// Live properties of an entry: (name in DAV:, XML content).
fn live_props(st: &St, e: &Entry) -> Vec<(&'static str, String)> {
    let mut out = vec![
        (
            "resourcetype",
            if e.coll {
                "<D:collection/>".into()
            } else {
                String::new()
            },
        ),
        ("displayname", esc(e.t.name())),
        ("getlastmodified", esc(&s3::http_date(e.modified))),
        ("creationdate", esc(&s3::iso_date(e.modified))),
        (
            "supportedlock",
            "<D:lockentry><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockentry>\
<D:lockentry><D:lockscope><D:shared/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockentry>"
                .into(),
        ),
        ("lockdiscovery", lockdiscovery(st, &e.t)),
    ];
    if !e.coll {
        out.push(("getcontentlength", e.size.to_string()));
        if let Some(t) = &e.etag {
            out.push(("getetag", esc(t)));
        }
        if let Some(c) = &e.content_type {
            out.push(("getcontenttype", esc(c)));
        }
    }
    out
}

enum PropReq {
    All,
    Names,
    Some(Vec<(String, String)>),
}

/// An empty element named `{ns}name`, declaring its namespace.
fn empty_prop(ns: &str, name: &str) -> String {
    if ns == DAV {
        format!("<D:{name}/>")
    } else if ns.is_empty() {
        format!("<{name} xmlns=\"\"/>")
    } else {
        format!("<X:{name} xmlns:X=\"{}\"/>", esc(ns))
    }
}

async fn propfind(
    st: &St,
    cred: &mut Cred,
    parts: &Parts,
    t: &Target,
    body: Body,
) -> DResult<Response> {
    let req = match read_xml(body).await? {
        None => PropReq::All,
        Some(root) => {
            if !root.is(DAV, "propfind") {
                return Err(fail(
                    StatusCode::BAD_REQUEST,
                    "expected a DAV:propfind body",
                ));
            }
            if root.child(DAV, "propname").is_some() {
                PropReq::Names
            } else if let Some(p) = root.child(DAV, "prop") {
                PropReq::Some(
                    p.elements()
                        .map(|e| (e.ns.clone(), e.name.clone()))
                        .collect(),
                )
            } else if root.child(DAV, "allprop").is_some() {
                PropReq::All
            } else {
                return Err(fail(StatusCode::BAD_REQUEST, "an empty DAV:propfind"));
            }
        }
    };
    let depth = parts
        .headers
        .get("depth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("infinity");
    let children = match depth.trim() {
        "0" => false,
        // Infinity is answered one level deep: a file manager asks for
        // one folder at a time, and the store may hold millions of files.
        _ => true,
    };
    let r = resolve(st, cred, t, false).await?;
    if !r.exists() {
        return Err(fail(StatusCode::NOT_FOUND, format!("no {}", t.href(false))));
    }
    let list = entries(st, cred, &r, children).await?;
    let mut out = String::new();
    for e in &list {
        let live = live_props(st, e);
        let dead = st.dav.props_of(&e.t.ds, &e.t.path);
        out.push_str(&format!(
            "<D:response><D:href>{}</D:href>",
            esc(&e.t.href(e.coll))
        ));
        let mut found = String::new();
        let mut missing = String::new();
        match &req {
            PropReq::All => {
                for (n, v) in &live {
                    found.push_str(&format!("<D:{n}>{v}</D:{n}>"));
                }
                for v in dead.values() {
                    found.push_str(v);
                }
            }
            PropReq::Names => {
                for (n, _) in &live {
                    found.push_str(&format!("<D:{n}/>"));
                }
                for (ns, n) in dead.keys() {
                    found.push_str(&empty_prop(ns, n));
                }
            }
            PropReq::Some(names) => {
                for (ns, n) in names {
                    if ns == DAV
                        && let Some((_, v)) = live.iter().find(|(x, _)| x == n)
                    {
                        found.push_str(&format!("<D:{n}>{v}</D:{n}>"));
                    } else if let Some(v) = dead.get(&(ns.clone(), n.clone())) {
                        found.push_str(v);
                    } else {
                        missing.push_str(&empty_prop(ns, n));
                    }
                }
            }
        }
        if !found.is_empty() || missing.is_empty() {
            out.push_str(&format!(
                "<D:propstat><D:prop>{found}</D:prop><D:status>{}</D:status></D:propstat>",
                status_line(StatusCode::OK)
            ));
        }
        if !missing.is_empty() {
            out.push_str(&format!(
                "<D:propstat><D:prop>{missing}</D:prop><D:status>{}</D:status></D:propstat>",
                status_line(StatusCode::NOT_FOUND)
            ));
        }
        out.push_str("</D:response>");
    }
    Ok(multistatus(out))
}

// -- writing ---------------------------------------------------------------------------

/// Imports a body into the gateway's store: (its blob, kept while the tag
/// lives; size; MD5).
async fn store_body(st: &St, body: Body) -> DResult<(blobs::TempTag, u64, [u8; 16])> {
    let cache = st.s3.cache().await?;
    let limit = st.upload_limit;
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(8);
    let stream =
        n0_future::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|x| (x, rx)) });
    let import = async {
        cache
            .store
            .blobs()
            .add_stream(stream)
            .await
            .temp_tag()
            .await
    };
    let feed = async move {
        let mut md5 = Md5::new();
        let mut n: u64 = 0;
        let mut data = body.into_data_stream();
        while let Some(chunk) = data.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(Err(std::io::Error::other("aborted"))).await;
                    return Err(fail(StatusCode::BAD_REQUEST, format!("read the body: {e}")));
                }
            };
            n += chunk.len() as u64;
            if n > limit {
                let _ = tx.send(Err(std::io::Error::other("too large"))).await;
                return Err(fail(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!(
                        "files are limited to {} here (`pumasi ui --max-upload`)",
                        pumasi_proto::store::format_size(limit)
                    ),
                ));
            }
            md5.update(&chunk);
            if tx.send(Ok(chunk)).await.is_err() {
                return Err(fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "the store stopped taking the body",
                ));
            }
        }
        drop(tx);
        Ok((n, <[u8; 16]>::from(md5.finalize())))
    };
    let (tag, fed) = tokio::join!(import, feed);
    let (n, md5) = fed?;
    let tag = tag.map_err(|e| {
        fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("store the body: {e}"),
        )
    })?;
    Ok((tag, n, md5))
}

fn check_path(path: &str) -> DResult<()> {
    s3::check_key(path).map_err(|e| fail(StatusCode::FORBIDDEN, e.msg))
}

/// The folder a new member goes in must exist (409 otherwise).
async fn need_parent(st: &St, cred: &mut Cred, t: &Target) -> DResult<Res> {
    let p = resolve(st, cred, &t.parent(), false).await?;
    if !p.is_coll() {
        return Err(fail(
            StatusCode::CONFLICT,
            format!("{} does not exist", t.parent().href(true)),
        ));
    }
    Ok(p)
}

async fn put(st: &St, cred: &mut Cred, parts: &Parts, t: &Target, body: Body) -> DResult<Response> {
    if t.path.is_empty() {
        return Err(fail(
            StatusCode::METHOD_NOT_ALLOWED,
            "a dataset is a folder: put files in it",
        ));
    }
    let r = resolve(st, cred, t, true).await?;
    if r.is_coll() {
        return Err(fail(StatusCode::METHOD_NOT_ALLOWED, "that is a folder"));
    }
    let tokens = conditions(st, cred, parts, &r).await?;
    let hdr = |n: &str| parts.headers.get(n).and_then(|v| v.to_str().ok());
    if hdr("if-none-match").is_some_and(|v| v.trim() == "*") && r.exists() {
        return Err(fail(StatusCode::PRECONDITION_FAILED, "it exists already"));
    }
    if let Some(m) = hdr("if-match")
        && !r.file().is_some_and(|o| s3::etag_matches(m, &o.etag()))
    {
        return Err(fail(
            StatusCode::PRECONDITION_FAILED,
            "If-Match does not match",
        ));
    }
    need_parent(st, cred, t).await?;
    check_locks(st, t, &tokens, false, !r.exists())?;
    if is_junk(t.name()) {
        let _ = axum::body::to_bytes(body, 64 << 20).await;
        return Ok(StatusCode::CREATED.into_response());
    }
    check_path(&t.path)?;
    let (tag, _size, md5) = store_body(st, body).await?;
    let etag = data_encoding::HEXLOWER.encode(&md5);
    let hash = tag.hash();
    let content_type = hdr("content-type")
        .filter(|c| !c.is_empty() && *c != "application/octet-stream")
        .map(str::to_string);
    s3::commit(
        st,
        cred,
        &t.ds,
        vec![(
            t.path.clone(),
            Some((
                hash,
                S3Meta {
                    hash: blobs::from_hash(hash),
                    etag: etag.clone(),
                    content_type,
                    meta: Vec::new(),
                    modified_unix: s3::now_unix(),
                },
            )),
        )],
    )
    .await?;
    drop(tag);
    let status = if r.exists() {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::CREATED
    };
    let mut resp = status.into_response();
    resp.headers_mut().insert(
        header::ETAG,
        s3::header_value(&format!("\"{etag}\"")).unwrap(),
    );
    Ok(resp)
}

/// The keys under a folder (every key for a dataset).
fn keys_under(l: &Listing, path: &str) -> Vec<String> {
    if path.is_empty() {
        return l.objects.iter().map(|o| o.key.clone()).collect();
    }
    let dir = format!("{path}/");
    let start = l.objects.partition_point(|o| o.key.as_str() < dir.as_str());
    l.objects[start..]
        .iter()
        .take_while(|o| o.key.starts_with(&dir))
        .map(|o| o.key.clone())
        .collect()
}

/// Removes a whole dataset (every version), unless a version is pinned.
async fn remove_dataset(st: &St, cred: &mut Cred, name: &str) -> DResult<()> {
    if let Ok(AdminResponse::StoreSettings(v)) = s3::call(
        st,
        cred,
        AdminOp::StoreSettings {
            name: Some(name.to_string()),
        },
    )
    .await
        && v.datasets.iter().any(|d| !d.settings.pinned.is_empty())
    {
        return Err(fail(
            StatusCode::FORBIDDEN,
            format!("dataset {name} has pinned versions; unpin them first (`pumasi store unpin`)"),
        ));
    }
    s3::call(
        st,
        cred,
        AdminOp::StoreRemove {
            name: name.to_string(),
            version: None,
        },
    )
    .await?;
    st.s3.forget_listings(name);
    Ok(())
}

async fn delete(st: &St, cred: &mut Cred, parts: &Parts, t: &Target) -> DResult<Response> {
    if t.is_root() {
        return Err(fail(StatusCode::FORBIDDEN, "the root cannot be deleted"));
    }
    let r = resolve(st, cred, t, true).await?;
    if !r.exists() {
        return Err(fail(StatusCode::NOT_FOUND, format!("no {}", t.href(false))));
    }
    let tokens = conditions(st, cred, parts, &r).await?;
    check_locks(st, t, &tokens, true, true)?;
    match &r.kind {
        Kind::Dataset => remove_dataset(st, cred, &t.ds).await?,
        Kind::File(_) => {
            if !is_junk(t.name()) {
                s3::commit(st, cred, &t.ds, vec![(t.path.clone(), None)]).await?;
            }
        }
        Kind::Dir => {
            let l = r.l.as_ref().expect("a folder has a listing");
            let gone: Vec<Change> = keys_under(l, &t.path)
                .into_iter()
                .map(|k| (k, None))
                .collect();
            if !gone.is_empty() {
                s3::commit(st, cred, &t.ds, gone).await?;
            }
        }
        Kind::Root | Kind::Missing => {}
    }
    st.dav.remove_dirs_under(&t.ds, &t.path);
    st.dav.remove_props_under(&t.ds, &t.path);
    remove_locks_under(st, t);
    keep_parent(st, t);
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// A new, empty dataset.
async fn create_dataset(st: &St, cred: &mut Cred, name: &str) -> DResult<()> {
    pumasi_proto::store::validate_dataset_name(name)
        .map_err(|e| fail(StatusCode::FORBIDDEN, format!("{e:#}")))?;
    let cache = st.s3.cache().await?;
    let root = blobs::Collection::default()
        .store(&cache.store)
        .await
        .map_err(|e| {
            fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("store the collection: {e}"),
            )
        })?;
    let client = st
        .backend
        .client(cred.token)
        .await
        .map_err(|e| fail(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")))?;
    client
        .push_collection(&cache.store, root.hash())
        .await
        .map_err(s3::from_cp)?;
    s3::call(
        st,
        cred,
        AdminOp::S3Commit {
            name: name.to_string(),
            base: None,
            root: blobs::from_hash(root.hash()),
            account: None,
            meta: Vec::new(),
        },
    )
    .await
    .map_err(|e| {
        if e.code == "OperationAborted" {
            fail(
                StatusCode::METHOD_NOT_ALLOWED,
                format!("{name} exists already"),
            )
        } else {
            e.into()
        }
    })?;
    st.s3.forget_listings(name);
    Ok(())
}

async fn mkcol(
    st: &St,
    cred: &mut Cred,
    parts: &Parts,
    t: &Target,
    body: Body,
) -> DResult<Response> {
    let b = axum::body::to_bytes(body, MAX_XML)
        .await
        .map_err(|_| fail(StatusCode::PAYLOAD_TOO_LARGE, "the body is too large"))?;
    if !b.is_empty() {
        return Err(fail(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "MKCOL takes no body here",
        ));
    }
    if t.is_root() {
        return Err(fail(StatusCode::METHOD_NOT_ALLOWED, "the root exists"));
    }
    let r = resolve(st, cred, t, true).await?;
    if r.exists() {
        return Err(fail(StatusCode::METHOD_NOT_ALLOWED, "it exists already"));
    }
    let tokens = conditions(st, cred, parts, &r).await?;
    if t.path.is_empty() {
        create_dataset(st, cred, &t.ds).await?;
        return Ok(StatusCode::CREATED.into_response());
    }
    need_parent(st, cred, t).await?;
    check_locks(st, t, &tokens, false, true)?;
    check_path(&t.path)?;
    st.dav.add_dir(&t.ds, &t.path);
    Ok(StatusCode::CREATED.into_response())
}

/// What a COPY or MOVE carries: files (path relative to the source, the
/// blob, what the gateway knows of it) and empty folders.
struct Moving {
    files: Vec<(String, blobs::Hash, Option<S3Meta>, String)>,
    dirs: Vec<String>,
}

fn collect(st: &St, r: &Res, deep: bool) -> Moving {
    let mut m = Moving {
        files: Vec::new(),
        dirs: Vec::new(),
    };
    let Some(l) = r.l.as_ref() else { return m };
    if let Some(o) = r.file() {
        m.files.push((
            String::new(),
            blobs::to_hash(&o.hash),
            o.meta.clone(),
            o.etag(),
        ));
        return m;
    }
    if !deep {
        return m;
    }
    let prefix = if r.t.path.is_empty() {
        String::new()
    } else {
        format!("{}/", r.t.path)
    };
    for o in &l.objects {
        if let Some(rest) = o.key.strip_prefix(&prefix) {
            m.files.push((
                rest.to_string(),
                blobs::to_hash(&o.hash),
                o.meta.clone(),
                o.etag(),
            ));
        }
    }
    m.dirs = st
        .dav
        .dirs_under(&r.t.ds, &r.t.path)
        .into_iter()
        .filter(|d| !d.is_empty())
        .collect();
    m
}

async fn copy_move(
    st: &St,
    cred: &mut Cred,
    parts: &Parts,
    t: &Target,
    mv: bool,
) -> DResult<Response> {
    let dest = destination(&parts.headers)?;
    if t.is_root() || dest.is_root() {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "the root cannot be copied or moved",
        ));
    }
    if dest.ds == t.ds && (under(&dest.path, &t.path) || under(&t.path, &dest.path)) {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "the source and the destination overlap",
        ));
    }
    let overwrite = parts
        .headers
        .get("overwrite")
        .and_then(|v| v.to_str().ok())
        .is_none_or(|v| !v.trim().eq_ignore_ascii_case("F"));
    let depth = parts
        .headers
        .get("depth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("infinity")
        .trim()
        .to_string();
    if mv && depth != "infinity" {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "MOVE takes Depth: infinity only",
        ));
    }
    let src = resolve(st, cred, t, true).await?;
    if !src.exists() {
        return Err(fail(StatusCode::NOT_FOUND, format!("no {}", t.href(false))));
    }
    let tokens = conditions(st, cred, parts, &src).await?;
    let to = resolve(st, cred, &dest, true).await?;
    if to.exists() && !overwrite {
        return Err(fail(
            StatusCode::PRECONDITION_FAILED,
            format!("{} exists and Overwrite is F", dest.href(false)),
        ));
    }
    if dest.path.is_empty() && !src.is_coll() {
        return Err(fail(
            StatusCode::CONFLICT,
            "a file cannot become a dataset: put it in one",
        ));
    }
    if !dest.path.is_empty() {
        need_parent(st, cred, &dest).await?;
    }
    if mv {
        check_locks(st, t, &tokens, true, true)?;
    }
    check_locks(st, &dest, &tokens, true, true)?;
    let moving = collect(st, &src, depth != "0");
    // The destination: a dataset is made if missing.
    if dest.path.is_empty() && !to.exists() {
        create_dataset(st, cred, &dest.ds).await?;
    }
    let mut changes: Vec<Change> = Vec::new();
    // What the destination held goes first (Overwrite: T).
    if let Some(l) = to.l.as_ref().filter(|_| to.exists()) {
        if to.file().is_some() {
            changes.push((dest.path.clone(), None));
        } else {
            changes.extend(keys_under(l, &dest.path).into_iter().map(|k| (k, None)));
        }
    }
    let same = dest.ds == t.ds;
    if mv
        && same
        && !t.path.is_empty()
        && let Some(l) = src.l.as_ref()
    {
        if src.file().is_some() {
            changes.push((t.path.clone(), None));
        } else {
            changes.extend(keys_under(l, &t.path).into_iter().map(|k| (k, None)));
        }
    }
    let now = s3::now_unix();
    for (rel_path, hash, meta, etag) in &moving.files {
        let key = join(&dest.path, rel_path);
        if is_junk(key.rsplit('/').next().unwrap_or("")) {
            continue;
        }
        check_path(&key)?;
        let meta = S3Meta {
            hash: blobs::from_hash(*hash),
            etag: etag.clone(),
            content_type: meta.as_ref().and_then(|m| m.content_type.clone()),
            meta: meta.as_ref().map(|m| m.meta.clone()).unwrap_or_default(),
            modified_unix: meta.as_ref().map_or(now, |m| m.modified_unix),
        };
        changes.push((key, Some((*hash, meta))));
    }
    if !changes.is_empty() {
        s3::commit(st, cred, &dest.ds, changes).await?;
    }
    // Empty folders and properties follow; locks stay behind.
    if to.exists() {
        st.dav.remove_dirs_under(&dest.ds, &dest.path);
        st.dav.remove_props_under(&dest.ds, &dest.path);
    }
    let copied_dirs: Vec<String> = moving.dirs.clone();
    for d in copied_dirs {
        st.dav.add_dir(&dest.ds, &join(&dest.path, &d));
    }
    if src.is_coll() && moving.files.is_empty() && !dest.path.is_empty() {
        st.dav.add_dir(&dest.ds, &dest.path);
    }
    if depth != "0" {
        st.dav.copy_props(&t.key(), &dest.key());
    }
    if mv {
        if t.path.is_empty() {
            remove_dataset(st, cred, &t.ds).await?;
        } else if !same && let Some(l) = src.l.as_ref() {
            let gone: Vec<Change> = if src.file().is_some() {
                vec![(t.path.clone(), None)]
            } else {
                keys_under(l, &t.path)
                    .into_iter()
                    .map(|k| (k, None))
                    .collect()
            };
            if !gone.is_empty() {
                s3::commit(st, cred, &t.ds, gone).await?;
            }
        }
        st.dav.remove_dirs_under(&t.ds, &t.path);
        st.dav.remove_props_under(&t.ds, &t.path);
        remove_locks_under(st, t);
        keep_parent(st, t);
    }
    Ok(if to.exists() {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::CREATED
    }
    .into_response())
}

async fn proppatch(
    st: &St,
    cred: &mut Cred,
    parts: &Parts,
    t: &Target,
    body: Body,
) -> DResult<Response> {
    let root = read_xml(body)
        .await?
        .filter(|r| r.is(DAV, "propertyupdate"))
        .ok_or_else(|| {
            fail(
                StatusCode::BAD_REQUEST,
                "expected a DAV:propertyupdate body",
            )
        })?;
    if t.is_root() {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "the root has no properties to set",
        ));
    }
    let r = resolve(st, cred, t, false).await?;
    if !r.exists() {
        return Err(fail(StatusCode::NOT_FOUND, format!("no {}", t.href(false))));
    }
    let tokens = conditions(st, cred, parts, &r).await?;
    check_locks(st, t, &tokens, false, false)?;
    // In document order: (set, element).
    let mut ops: Vec<(bool, &Element)> = Vec::new();
    for op in root.elements() {
        let set = if op.is(DAV, "set") {
            true
        } else if op.is(DAV, "remove") {
            false
        } else {
            continue;
        };
        if let Some(p) = op.child(DAV, "prop") {
            for e in p.elements() {
                ops.push((set, e));
            }
        }
    }
    // Live properties are the server's: refusing one fails them all.
    let refused = ops.iter().any(|(_, e)| e.ns == DAV);
    let mut out = format!("<D:response><D:href>{}</D:href>", esc(&t.href(r.is_coll())));
    if refused {
        let (bad, rest): (Vec<_>, Vec<_>) = ops.iter().partition(|(_, e)| e.ns == DAV);
        for (list, status) in [
            (bad, StatusCode::FORBIDDEN),
            (rest, StatusCode::FAILED_DEPENDENCY),
        ] {
            if list.is_empty() {
                continue;
            }
            let props: String = list
                .iter()
                .map(|(_, e)| empty_prop(&e.ns, &e.name))
                .collect();
            out.push_str(&format!(
                "<D:propstat><D:prop>{props}</D:prop><D:status>{}</D:status></D:propstat>",
                status_line(status)
            ));
        }
    } else {
        let mut props = st.dav.props.lock().unwrap();
        if props.len() >= MAX_KEPT && !props.contains_key(&t.key()) {
            return Err(fail(
                StatusCode::INSUFFICIENT_STORAGE,
                "too many resources with properties",
            ));
        }
        let map = props.entry(t.key()).or_default();
        for (set, e) in &ops {
            let k = (e.ns.clone(), e.name.clone());
            if *set {
                map.insert(k, e.write());
            } else {
                map.remove(&k);
            }
        }
        if map.is_empty() {
            props.remove(&t.key());
        }
        let names: String = ops
            .iter()
            .map(|(_, e)| empty_prop(&e.ns, &e.name))
            .collect();
        out.push_str(&format!(
            "<D:propstat><D:prop>{names}</D:prop><D:status>{}</D:status></D:propstat>",
            status_line(StatusCode::OK)
        ));
    }
    out.push_str("</D:response>");
    Ok(multistatus(out))
}

fn lock_timeout(headers: &HeaderMap) -> u64 {
    let v = headers
        .get("timeout")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    for part in v.split(',') {
        let p = part.trim();
        if let Some(n) = p
            .strip_prefix("Second-")
            .and_then(|n| n.parse::<u64>().ok())
        {
            return n.clamp(1, MAX_LOCK_SECS);
        }
        if p.eq_ignore_ascii_case("Infinite") {
            return MAX_LOCK_SECS;
        }
    }
    MAX_LOCK_SECS
}

fn lock_response(status: StatusCode, l: &Lock) -> Response {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:prop xmlns:D=\"DAV:\"><D:lockdiscovery>{}</D:lockdiscovery></D:prop>",
        activelock(l)
    );
    let mut r = (
        status,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        body,
    )
        .into_response();
    if let Some(v) = s3::header_value(&format!("<{}>", l.token)) {
        r.headers_mut().insert("lock-token", v);
    }
    r
}

async fn lock(
    st: &St,
    cred: &mut Cred,
    parts: &Parts,
    t: &Target,
    body: Body,
) -> DResult<Response> {
    if t.is_root() {
        return Err(fail(StatusCode::FORBIDDEN, "the root cannot be locked"));
    }
    let info = read_xml(body).await?;
    let secs = lock_timeout(&parts.headers);
    let r = resolve(st, cred, t, true).await?;
    let Some(info) = info else {
        // A refresh: the If header names the lock.
        let h = parts
            .headers
            .get("if")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "a lock refresh needs an If header"))?;
        let tokens = IfHeader::parse(h)?.tokens();
        let mut locks = st.dav.live_locks();
        let l = locks
            .iter_mut()
            .find(|l| {
                tokens.contains(&l.token)
                    && l.ds == t.ds
                    && (l.path == t.path || (l.infinite && under(&t.path, &l.path)))
            })
            .ok_or_else(|| {
                fail(
                    StatusCode::PRECONDITION_FAILED,
                    "no such lock on this resource",
                )
            })?;
        l.secs = secs;
        l.until = Instant::now() + Duration::from_secs(secs);
        return Ok(lock_response(StatusCode::OK, l));
    };
    if !info.is(DAV, "lockinfo") {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "expected a DAV:lockinfo body",
        ));
    }
    let exclusive = info
        .child(DAV, "lockscope")
        .is_none_or(|s| s.child(DAV, "shared").is_none());
    let owner = info.child(DAV, "owner").map(|o| {
        let mut e = o.clone();
        e.ns = DAV.into();
        // Written inside `D:` responses: keep the D prefix meaning DAV:.
        e.write()
            .replacen("<ns0:owner xmlns:ns0=\"DAV:\"", "<D:owner", 1)
            .replace("</ns0:owner>", "</D:owner>")
    });
    let infinite = parts
        .headers
        .get("depth")
        .and_then(|v| v.to_str().ok())
        .is_none_or(|d| d.trim() != "0");
    let tokens = conditions(st, cred, parts, &r).await?;
    if !r.exists() {
        // A lock on an unmapped URL makes an empty file there.
        if t.path.is_empty() {
            return Err(fail(
                StatusCode::CONFLICT,
                "make the dataset (MKCOL) before locking it",
            ));
        }
        need_parent(st, cred, t).await?;
        check_locks(st, t, &tokens, false, true)?;
    }
    {
        let locks = st.dav.live_locks();
        for l in locks.iter().filter(|l| l.ds == t.ds) {
            let overlaps = l.path == t.path
                || (l.infinite && under(&t.path, &l.path))
                || (infinite && strictly_under(&l.path, &t.path));
            if overlaps && (l.exclusive || exclusive) {
                return Err(fail(
                    StatusCode::LOCKED,
                    format!("{} is locked", t.href(false)),
                ));
            }
        }
        if locks.len() >= MAX_KEPT {
            return Err(fail(StatusCode::INSUFFICIENT_STORAGE, "too many locks"));
        }
    }
    let created = !r.exists();
    if created {
        check_path(&t.path)?;
        let cache = st.s3.cache().await?;
        let tag = cache
            .store
            .blobs()
            .add_bytes(Bytes::new())
            .temp_tag()
            .await
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("store: {e}")))?;
        let hash = tag.hash();
        s3::commit(
            st,
            cred,
            &t.ds,
            vec![(
                t.path.clone(),
                Some((
                    hash,
                    S3Meta {
                        hash: blobs::from_hash(hash),
                        etag: data_encoding::HEXLOWER.encode(&<[u8; 16]>::from(Md5::digest(b""))),
                        content_type: None,
                        meta: Vec::new(),
                        modified_unix: s3::now_unix(),
                    },
                )),
            )],
        )
        .await?;
        drop(tag);
    }
    let l = Lock {
        token: format!("opaquelocktoken:{}", uuid_v4()),
        ds: t.ds.clone(),
        path: t.path.clone(),
        infinite: infinite && r.is_coll(),
        exclusive,
        owner: owner.unwrap_or_default(),
        secs,
        until: Instant::now() + Duration::from_secs(secs),
    };
    let resp = lock_response(
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        &l,
    );
    st.dav.live_locks().push(l);
    Ok(resp)
}

fn uuid_v4() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = data_encoding::HEXLOWER.encode(&b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

async fn unlock(st: &St, cred: &mut Cred, parts: &Parts, t: &Target) -> DResult<Response> {
    let token = parts
        .headers
        .get("lock-token")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_string()
        })
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "a Lock-Token header is needed"))?;
    let _ = resolve(st, cred, t, false).await?;
    let mut locks = st.dav.live_locks();
    let before = locks.len();
    locks.retain(|l| {
        !(l.token == token
            && l.ds == t.ds
            && (l.path == t.path || (l.infinite && under(&t.path, &l.path))))
    });
    if locks.len() == before {
        return Err(fail(
            StatusCode::CONFLICT,
            "that lock token is not a lock on this resource",
        ));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_hrefs() {
        let t = parse_target("/dav/data/a%20b/c.txt").unwrap();
        assert_eq!(t.ds, "data");
        assert_eq!(t.path, "a b/c.txt");
        assert_eq!(t.href(false), "/dav/data/a%20b/c.txt");
        assert_eq!(t.parent().path, "a b");
        assert_eq!(t.parent().parent().path, "");
        assert!(t.parent().parent().parent().is_root());
        assert_eq!(parse_target("/dav/").unwrap().href(true), "/dav/");
        assert_eq!(parse_target("/dav/x/").unwrap().href(true), "/dav/x/");
        assert!(parse_target("/dav/x/../y").is_err());
        assert!(parse_target("/dav/x/a%2Fb").is_err());
        let mut h = HeaderMap::new();
        h.insert(
            "destination",
            HeaderValue::from_static("http://127.0.0.1:8080/dav/x/new%20name"),
        );
        assert_eq!(destination(&h).unwrap().path, "new name");
        h.insert("destination", HeaderValue::from_static("/elsewhere/x"));
        assert!(destination(&h).is_err());
    }

    #[test]
    fn if_headers() {
        let h = IfHeader::parse(
            "(<opaquelocktoken:abc> [\"etag\"]) (Not <DAV:no-lock>) </dav/x/y> ([W/\"e\"])",
        )
        .unwrap();
        assert_eq!(h.lists.len(), 3);
        assert_eq!(h.lists[0].1.len(), 2);
        assert!(h.lists[1].1[0].0);
        assert_eq!(h.lists[2].0.as_deref(), Some("/dav/x/y"));
        assert_eq!(
            h.tokens(),
            HashSet::from(["opaquelocktoken:abc".to_string()])
        );
        assert!(IfHeader::parse("(junk)").is_err());
        assert!(IfHeader::parse("()").is_err());
        assert!(etag_eq("W/\"a\"", "\"a\""));
    }

    #[test]
    fn helpers() {
        assert!(under("a/b", "a"));
        assert!(under("a", "a"));
        assert!(!under("ab", "a"));
        assert!(under("x", ""));
        assert!(!strictly_under("a", "a"));
        assert_eq!(rel("a/b/c", "a"), "b/c");
        assert_eq!(rel("a", "a"), "");
        assert_eq!(join("", "b"), "b");
        assert_eq!(join("a", ""), "a");
        assert!(is_junk("._x.txt"));
        assert!(is_junk(".DS_Store"));
        assert!(!is_junk("x._y"));
        assert_eq!(enc("a b/é"), "a%20b%2F%C3%A9");
        assert_eq!(uuid_v4().len(), 36);
    }
}
