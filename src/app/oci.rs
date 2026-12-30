use super::product::clean;
use super::*;
use base64::Engine;
use regex::Regex;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::LazyLock;
use std::time::Duration;
use ureq::http::{Method, Request, Response};
use url::Url;

const CODE_REGISTRY: &str = "REGISTRY_FAILED";
const CODE_REGISTRY_AUTH: &str = "REGISTRY_AUTH";
const CODE_CORRUPT: &str = "BUNDLE_CORRUPT";

const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const EMPTY_TYPE: &str = "application/vnd.oci.empty.v1+json";
const EMPTY_DIGEST: &str = "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
const BUNDLE_TYPE: &str = "application/vnd.rizome.bundle.v1";
const LAYER_TYPE: &str = "application/vnd.rizome.bundle.layer.v1.tar";
const VERSION_AT: &str = "dev.rizome.bundle.version";

const MAX_MANIFEST: u64 = 1 << 20;
const MAX_LAYER: u64 = 64 << 20;

const LOGIN_FIX: &str = "docker login <registry>, or set RIZOME_REGISTRY_USERNAME and RIZOME_REGISTRY_PASSWORD";

fn re(r: &str) -> Regex {
    Regex::new(r).expect("valid regex")
}

static REPO: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*(/[a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*)*$"));
static TAG: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-zA-Z0-9_][a-zA-Z0-9._-]{0,127}$"));
static DIGEST: LazyLock<Regex> = LazyLock::new(|| re(r"^sha256:[a-f0-9]{64}$"));
static HOST: LazyLock<Regex> = LazyLock::new(|| re(r"^([a-zA-Z0-9.-]+|\[[a-fA-F0-9:]+\])(:[0-9]+)?$"));
static ERROR_CODE: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Z_]{1,40}$"));
static AUTH_PARAM: LazyLock<Regex> = LazyLock::new(|| re(r#"([a-zA-Z_]+)="([^"]*)""#));

#[derive(Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Descriptor {
    media_type: String,
    digest: String,
    size: i64,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct OciManifest {
    schema_version: i64,
    media_type: String,
    artifact_type: String,
    config: Descriptor,
    layers: Vec<Descriptor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    annotations: Option<BTreeMap<String, String>>,
}

fn descriptor(media_type: &str, digest: &str, size: usize) -> Descriptor {
    Descriptor { media_type: media_type.into(), digest: digest.into(), size: size as i64 }
}

fn manifest_of(layer: &[u8]) -> OciManifest {
    OciManifest {
        schema_version: 2, media_type: MANIFEST_TYPE.into(), artifact_type: BUNDLE_TYPE.into(),
        config: descriptor(EMPTY_TYPE, EMPTY_DIGEST, 2), layers: vec![descriptor(LAYER_TYPE, &digest_of(layer), layer.len())],
        annotations: None,
    }
}

struct Reference {
    host: String,
    repo: String,
    tag: String,
    digest: String,
}

impl Reference {
    fn target(&self) -> &str {
        if self.digest.is_empty() { &self.tag } else { &self.digest }
    }
}

fn parse_ref(s: &str) -> Result<Reference, Errors> {
    let bad = || fail(CODE_BAD_INPUT, "invalid OCI reference", "use <host>/<repository>:<tag> or <host>/<repository>@sha256:<digest>");
    let s = s.strip_prefix("oci://").unwrap_or(s);
    let (s, digest) = s.split_once('@').unwrap_or((s, ""));
    let (host, repo) = s.split_once('/').ok_or_else(bad)?;
    if !HOST.is_match(host) || (!host.contains(['.', ':']) && host != "localhost") {
        return Err(bad());
    }
    let (repo, tag) = repo.split_once(':').map_or((repo, None), |(r, t)| (r, Some(t)));
    if !REPO.is_match(repo) || tag.is_some_and(|t| !TAG.is_match(t)) || (!digest.is_empty() && !DIGEST.is_match(digest)) {
        return Err(bad());
    }
    let r = Reference { host: host.into(), repo: repo.into(), tag: tag.unwrap_or_default().into(), digest: digest.into() };
    if r.target().is_empty() {
        return Err(bad());
    }
    Ok(r)
}

#[derive(Debug, Serialize)]
pub(crate) struct BundlePushResult {
    pub reference: String,
    pub digest: String,
    pub version: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct BundlePullResult {
    pub bundle: String,
    pub digest: String,
    pub version: String,
}

fn files_err(e: impl std::fmt::Display) -> Errors {
    fail(CODE_FILES, e.to_string(), "")
}

fn corrupt(msg: impl Into<String>) -> Errors {
    fail(CODE_CORRUPT, msg, "do not install this bundle; push it again from a good copy")
}

fn digest_of(b: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(b)))
}

pub(crate) fn push_bundle(dir: &str, reference: &str) -> Result<BundlePushResult, Errors> {
    let r = parse_ref(reference)?;
    let dir = clean(Path::new(dir));
    let m = verify_bundle(&dir, "")?;
    let layer = pack(&dir).map_err(files_err)?;
    if layer.len() as u64 > MAX_LAYER {
        return Err(files_err("the bundle is larger than 64 MiB"));
    }
    let mut om = manifest_of(&layer);
    om.annotations = Some(BTreeMap::from([(VERSION_AT.to_string(), m.version.clone())]));
    let mb = crate::gojson::marshal(&om).into_bytes();
    let digest = digest_of(&mb);
    if !r.digest.is_empty() && r.digest != digest {
        return Err(fail(CODE_BAD_INPUT, format!("the bundle has digest {digest}, not the digest in the reference"), "push to a tag"));
    }
    let mut c = Registry::new(&r)?;
    c.upload(b"{}")?;
    c.upload(&layer)?;
    let url = c.url(&format!("manifests/{}", r.target()))?;
    let (_, res) = c.request(Method::PUT, &url, MANIFEST_TYPE, &mb)?;
    if res.status() != 201 {
        return Err(c.status(res.status().as_u16(), "put the manifest"));
    }
    Ok(BundlePushResult { reference: format!("{}/{}@{digest}", r.host, r.repo), digest, version: m.version })
}

pub(crate) fn pull_bundle(reference: &str, out: &Path, pub_key: &str) -> Result<BundlePullResult, Errors> {
    let r = parse_ref(reference)?;
    let mut c = Registry::new(&r)?;
    let mb = c.get(&format!("manifests/{}", r.target()), MAX_MANIFEST)?;
    let digest = digest_of(&mb);
    if !r.digest.is_empty() && r.digest != digest {
        return Err(corrupt("the manifest does not match its digest"));
    }
    let om: OciManifest = serde_json::from_slice(&mb).unwrap_or_default();
    if om.schema_version != 2 || om.media_type != MANIFEST_TYPE || om.artifact_type != BUNDLE_TYPE || om.layers.len() != 1
        || om.layers[0].media_type != LAYER_TYPE || om.config != descriptor(EMPTY_TYPE, EMPTY_DIGEST, 2) {
        return Err(corrupt("the manifest is not a rizome bundle"));
    }
    let l = &om.layers[0];
    if !DIGEST.is_match(&l.digest) || l.size <= 0 || l.size as u64 > MAX_LAYER {
        return Err(corrupt("the layer descriptor has a bad digest or size (limit 64 MiB)"));
    }
    let layer = c.get(&format!("blobs/{}", l.digest), l.size as u64)?;
    if layer.len() as i64 != l.size || digest_of(&layer) != l.digest {
        return Err(corrupt("the layer does not match its digest and size"));
    }
    std::fs::create_dir_all(out).map_err(files_err)?;
    let tmp = out.join(format!(".pull-{}", rand::random::<u64>()));
    private_dir(&tmp).map_err(files_err)?;
    let res = install(&layer, &tmp, out, pub_key);
    if res.is_err() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    res.map(|(bundle, version)| BundlePullResult { bundle, digest, version })
}

fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
}

fn install(layer: &[u8], tmp: &Path, out: &Path, pub_key: &str) -> Result<(String, String), Errors> {
    unpack(layer, tmp).map_err(|e| corrupt(format!("bad bundle archive: {e}")))?;
    let m = verify_bundle(tmp, pub_key)?;
    if version::split(&m.version).is_none() || m.version.contains('\\') {
        return Err(corrupt("manifest.json has a bad version"));
    }
    let dir = clean(&out.join(format!("{}.bundle", m.version.replace('/', "-"))));
    if !matches!(std::fs::symlink_metadata(&dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return Err(fail(CODE_EXISTS, format!("{} exists", dir.display()), "remove it or pass another --out"));
    }
    #[cfg(unix)]
    std::fs::set_permissions(tmp, std::os::unix::fs::PermissionsExt::from_mode(0o755)).map_err(files_err)?;
    std::fs::rename(tmp, &dir).map_err(files_err)?;
    Ok((dir.to_string_lossy().into_owned(), m.version))
}

fn collect(path: &Path, rel: &str, names: &mut Vec<String>) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.is_dir() {
        if rel == ".rizome" {
            return Ok(());
        }
        let mut entries = std::fs::read_dir(path).and_then(|d| d.map(|e| e.map(|e| e.file_name())).collect::<Result<Vec<_>, _>>())
            .map_err(|e| format!("{}: {e}", path.display()))?;
        entries.sort();
        for e in entries {
            let name = e.to_string_lossy();
            let rel = if rel.is_empty() { name.into_owned() } else { format!("{rel}/{name}") };
            collect(&path.join(&e), &rel, names)?;
        }
    } else if meta.is_file() {
        names.push(rel.to_string());
    } else {
        return Err(format!("{} is not a regular file", if rel.is_empty() { "." } else { rel }));
    }
    Ok(())
}

fn pack(dir: &Path) -> Result<Vec<u8>, String> {
    let mut names = Vec::new();
    collect(dir, "", &mut names)?;
    names.sort();
    let mut out = Vec::new();
    for n in &names {
        let file = dir.join(n);
        add(&mut out, n, &std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?);
    }
    out.resize(out.len() + 1024, 0);
    Ok(out)
}

fn ascii(s: &str) -> Vec<u8> {
    s.bytes().filter(|b| b.is_ascii() && *b != 0).collect()
}

fn split_ustar(name: &str) -> Option<(&str, &str)> {
    if name.len() <= 100 || !name.is_ascii() {
        return None;
    }
    let i = name[..name.len().min(156)].rfind('/')?;
    let (prefix, suffix) = (&name[..i], &name[i + 1..]);
    (!prefix.is_empty() && prefix.len() <= 155 && !suffix.is_empty() && suffix.len() <= 100).then_some((prefix, suffix))
}

fn add(out: &mut Vec<u8>, name: &str, data: &[u8]) {
    if let Some((prefix, suffix)) = split_ustar(name) {
        return entry(out, suffix.as_bytes(), prefix, 0o644, b'0', data);
    }
    if name.len() > 100 || !name.is_ascii() {
        let mut size = name.len() + "path".len() + 3;
        size += size.to_string().len();
        let mut record = format!("{size} path={name}\n");
        if record.len() != size {
            record = format!("{} path={name}\n", record.len());
        }
        let (parent, base) = name.rsplit_once('/').map_or((String::new(), name), |(d, b)| (format!("{d}/"), b));
        let mut x = ascii(&format!("{parent}PaxHeaders.0/{base}"));
        x.truncate(100);
        while x.last() == Some(&b'/') {
            x.pop();
        }
        entry(out, &x, "", 0, b'x', record.as_bytes());
    }
    let full = ascii(name);
    let mut short = full[..full.len().min(100)].to_vec();
    if full.len() > 100 && short[99] == b'/' {
        let end = short[..99].iter().rposition(|b| *b != b'/').map_or(0, |i| i + 1);
        short[end] = 0;
    }
    entry(out, &short, "", 0o644, b'0', data);
}

fn entry(out: &mut Vec<u8>, name: &[u8], prefix: &str, mode: u32, flag: u8, data: &[u8]) {
    let mut h = [0u8; 512];
    let mut put = |at: usize, v: &[u8]| h[at..at + v.len()].copy_from_slice(v);
    put(0, name);
    put(100, format!("{mode:07o}\0").as_bytes());
    put(108, b"0000000\x000000000\0");
    put(124, format!("{:011o}\0", data.len()).as_bytes());
    put(136, b"00000000000\0");
    put(148, b"        ");
    put(156, &[flag]);
    put(257, b"ustar\x0000");
    if flag != b'x' {
        put(329, b"0000000\x000000000\0");
    }
    put(345, prefix.as_bytes());
    let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(512), 0);
}

const BAD_HEADER: &str = "archive/tar: invalid tar header";
const SHORT: &str = "unexpected EOF";

fn cstr(b: &[u8]) -> &[u8] {
    b.split(|c| *c == 0).next().unwrap_or_default()
}

fn octal(b: &[u8]) -> Result<u64, String> {
    let s = std::str::from_utf8(b).map_err(|_| BAD_HEADER)?.trim_matches([' ', '\0']);
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|_| BAD_HEADER.into())
}

fn pax_records(mut b: &[u8]) -> Option<(Option<Vec<u8>>, Option<u64>)> {
    let (mut path, mut size) = (None, None);
    while !b.is_empty() {
        let space = b.iter().position(|c| *c == b' ')?;
        let n: usize = std::str::from_utf8(&b[..space]).ok()?.parse().ok()?;
        let record = b.get(space + 1..n)?.strip_suffix(b"\n")?;
        let eq = record.iter().position(|c| *c == b'=')?;
        let (key, value) = (&record[..eq], &record[eq + 1..]);
        if key == b"path" && !value.is_empty() {
            if value.contains(&0) {
                return None;
            }
            path = Some(value.to_vec());
        } else if key == b"size" && !value.is_empty() {
            size = Some(std::str::from_utf8(value).ok()?.parse().ok()?);
        }
        b = &b[n..];
    }
    Some((path, size))
}

fn unpack(mut rest: &[u8], dir: &Path) -> Result<(), String> {
    let mut pax = (None, None);
    let mut total = 0u64;
    while !rest.is_empty() {
        let (h, after) = rest.split_at_checked(512).ok_or(SHORT)?;
        rest = after;
        if h.iter().all(|b| *b == 0) {
            return match rest.get(..512) {
                None if rest.is_empty() => Ok(()),
                None => Err(SHORT.into()),
                Some(next) if next.iter().all(|b| *b == 0) => Ok(()),
                Some(_) => Err(BAD_HEADER.into()),
            };
        }
        let sum: u64 = h.iter().enumerate().map(|(i, b)| u64::from(if (148..156).contains(&i) { b' ' } else { *b })).sum();
        if octal(&h[148..156])? != sum {
            return Err(BAD_HEADER.into());
        }
        let mut size = octal(&h[124..136])?;
        let mut flag = h[156];
        let take = |rest: &mut &[u8], size: u64| -> Result<Vec<u8>, String> {
            let n = usize::try_from(size).map_err(|_| SHORT)?;
            let data = rest.get(..n).ok_or(SHORT)?.to_vec();
            *rest = rest.get(n.next_multiple_of(512)..).ok_or(SHORT)?;
            Ok(data)
        };
        if flag == b'x' {
            if size > MAX_MANIFEST {
                return Err(BAD_HEADER.into());
            }
            pax = pax_records(&take(&mut rest, size)?).ok_or(BAD_HEADER)?;
            continue;
        }
        let (path, pax_size) = std::mem::take(&mut pax);
        size = pax_size.unwrap_or(size);
        let name = path.unwrap_or_else(|| {
            let prefix = cstr(&h[345..500]);
            if &h[257..263] == b"ustar\0" && !prefix.is_empty() {
                [prefix, b"/", cstr(&h[..100])].concat()
            } else {
                cstr(&h[..100]).to_vec()
            }
        });
        if flag == 0 {
            flag = if name.ends_with(b"/") { b'5' } else { b'0' };
        }
        let text = String::from_utf8_lossy(&name);
        let first = text.split('/').next().unwrap_or_default();
        if flag != b'0' || std::str::from_utf8(&name).is_err() || text.split('/').any(|e| matches!(e, "" | "." | ".."))
            || text.contains(['\\', ':', '\0']) || first.eq_ignore_ascii_case(".rizome") {
            return Err(format!("unsafe entry {text:?}"));
        }
        total = total.saturating_add(size);
        if total > MAX_LAYER {
            return Err("the files are larger than 64 MiB".into());
        }
        let data = take(&mut rest, size)?;
        write_new(&dir.join(&*text), &data)?;
    }
    Ok(())
}

fn write_new(path: &Path, data: &[u8]) -> Result<(), String> {
    let mut d = std::fs::DirBuilder::new();
    d.recursive(true);
    let mut f = std::fs::OpenOptions::new();
    f.write(true).create_new(true);
    #[cfg(unix)]
    {
        std::os::unix::fs::DirBuilderExt::mode(&mut d, 0o755);
        std::os::unix::fs::OpenOptionsExt::mode(&mut f, 0o644);
    }
    let parent = path.parent().unwrap_or(path);
    d.create(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    f.open(path).and_then(|mut f| f.write_all(data)).map_err(|e| format!("open {}: {e}", path.display()))
}

fn is_localhost(u: &Url) -> bool {
    match u.host() {
        Some(url::Host::Domain(d)) => d == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.to_canonical().is_loopback(),
        None => false,
    }
}

fn host_of(u: &Url) -> String {
    let host = u.host_str().unwrap_or_default();
    u.port().map_or_else(|| host.to_string(), |p| format!("{host}:{p}"))
}

fn network_error(e: ureq::Error) -> String {
    match e {
        ureq::Error::Io(e) => e.to_string(),
        ureq::Error::BadUri(_) => "invalid URL".into(),
        ureq::Error::RequireHttpsOnly(_) => "HTTPS is required".into(),
        e => e.to_string(),
    }
}

fn set_query(u: &mut Url, set: &[(&str, &str)]) {
    let mut q: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in u.query_pairs() {
        q.entry(k.into_owned()).or_default().push(v.into_owned());
    }
    for (k, v) in set {
        q.insert(k.to_string(), vec![v.to_string()]);
    }
    u.query_pairs_mut().clear().extend_pairs(q.iter().flat_map(|(k, vs)| vs.iter().map(move |v| (k, v))));
}

struct Registry<'a> {
    r: &'a Reference,
    base: Url,
    local: bool,
    auth: String,
    agent: ureq::Agent,
}

type Reply = (Url, Response<ureq::Body>);

impl<'a> Registry<'a> {
    fn new(r: &'a Reference) -> Result<Self, Errors> {
        let host = if r.host == "docker.io" { "registry-1.docker.io" } else { &r.host };
        let mut base = Url::parse(&format!("https://{host}/")).map_err(|_| fail(CODE_REGISTRY, format!("invalid URL from the registry {}", r.host), ""))?;
        let local = is_localhost(&base);
        if local {
            base = Url::parse(&format!("http://{host}/")).map_err(files_err)?;
        }
        #[allow(deprecated)]
        let tls = ureq::tls::TlsConfig::builder()
            .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .build();
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(600)))
            .tls_config(tls)
            .build()
            .into();
        Ok(Registry { r, base, local, auth: String::new(), agent })
    }

    fn secure(&self, u: &Url) -> bool {
        u.scheme() == "https" || (self.local && u.scheme() == "http" && is_localhost(u))
    }

    fn url(&self, path: &str) -> Result<Url, Errors> {
        self.base.join(&format!("v2/{}/{path}", self.r.repo)).map_err(files_err)
    }

    fn once(&self, method: &Method, u: &Url, headers: &[(&str, &str)], body: &[u8]) -> Result<Response<ureq::Body>, ureq::Error> {
        let mut req = Request::builder().method(method).uri(u.as_str());
        for (k, v) in headers.iter().filter(|(_, v)| !v.is_empty()) {
            req = req.header(*k, *v);
        }
        let local = is_localhost(u);
        if method == Method::GET || method == Method::HEAD {
            let mut req = req.body(())?;
            if local {
                req = self.agent.configure_request(req).proxy(None).build();
            }
            self.agent.run(req)
        } else {
            let mut req = req.body(body)?;
            if local {
                req = self.agent.configure_request(req).proxy(None).build();
            }
            self.agent.run(req)
        }
    }

    fn send(&self, method: Method, u: &Url, content_type: &str, auth: &str, body: &[u8]) -> Result<Reply, Errors> {
        let failed = |e: String| fail(CODE_REGISTRY, format!("{method} {}: {e}", host_of(u)), "check the reference and the network");
        let accept = if method == Method::GET && u.path().contains("/manifests/") { MANIFEST_TYPE } else { "" };
        let secret_body = content_type == "application/x-www-form-urlencoded";
        let (mut m, mut cur, mut body) = (method.clone(), u.clone(), body);
        for hop in 1.. {
            let auth = if cur.origin() == u.origin() { auth } else { "" };
            let res = self.once(&m, &cur, &[("Content-Type", content_type), ("Accept", accept), ("Authorization", auth)], body)
                .map_err(|e| failed(network_error(e)))?;
            let status = res.status().as_u16();
            let location = res.headers().get("Location").map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned()).unwrap_or_default();
            if !matches!(status, 301 | 302 | 303 | 307 | 308) || location.is_empty() {
                return Ok((cur, res));
            }
            let next = cur.join(&location).map_err(|_| failed("failed to parse Location header".into()))?;
            if hop >= 10 {
                return Err(failed("too many redirects".into()));
            }
            if !self.secure(&next) {
                return Err(failed("redirect to a URL without HTTPS".into()));
            }
            if status < 307 {
                if m != Method::HEAD {
                    m = Method::GET;
                }
                body = &[];
            } else if secret_body && next.origin() != u.origin() {
                return Err(failed("redirect to another host".into()));
            }
            cur = next;
        }
        unreachable!()
    }

    fn request(&mut self, method: Method, u: &Url, content_type: &str, body: &[u8]) -> Result<Reply, Errors> {
        let own = u.origin() == self.base.origin();
        let auth = if own { self.auth.clone() } else { String::new() };
        let (at, res) = self.send(method.clone(), u, content_type, &auth, body)?;
        if res.status() != 401 || !own || host_of(&at) != host_of(&self.base) {
            return Ok((at, res));
        }
        let challenge = res.headers().get("WWW-Authenticate").map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned()).unwrap_or_default();
        drop(res);
        self.login(&challenge)?;
        self.send(method, u, content_type, &self.auth, body)
    }

    fn login(&mut self, challenge: &str) -> Result<(), Errors> {
        let denied = || fail(CODE_REGISTRY_AUTH, format!("{} refused the request: authentication failed", self.r.host), LOGIN_FIX);
        let (scheme, rest) = challenge.split_once(' ').unwrap_or((challenge, ""));
        let cred = credentials(&self.r.host);
        let basic = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", cred.user, cred.secret)));
        if scheme.eq_ignore_ascii_case("basic") {
            if cred.user.is_empty() {
                return Err(denied());
            }
            self.auth = basic;
            return Ok(());
        }
        let params: BTreeMap<String, &str> = AUTH_PARAM.captures_iter(rest)
            .map(|c| (c[1].to_lowercase(), c.get(2).map_or("", |v| v.as_str()))).collect();
        let mut u = params.get("realm").and_then(|r| Url::parse(r).ok())
            .filter(|u| scheme.eq_ignore_ascii_case("bearer") && self.secure(u)).ok_or_else(denied)?;
        let mut q: Vec<(&str, &str)> = ["service", "scope"].into_iter()
            .filter_map(|k| params.get(k).filter(|v| !v.is_empty()).map(|v| (k, *v))).collect();
        let (mut method, mut content_type, mut auth, mut body) = (Method::GET, "", "", String::new());
        if !cred.refresh.is_empty() {
            q.extend([("grant_type", "refresh_token"), ("refresh_token", cred.refresh.as_str()), ("client_id", "rizome")]);
            let mut form = u.clone();
            set_query(&mut form, &q);
            (method, content_type, body) = (Method::POST, "application/x-www-form-urlencoded", form.query().unwrap_or_default().to_string());
        } else {
            set_query(&mut u, &q);
            if u.query() == Some("") {
                u.set_query(None);
            }
            if !cred.user.is_empty() {
                auth = &basic;
            }
        }
        let (_, res) = self.send(method, &u, content_type, auth, body.as_bytes())?;
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Token {
            token: Option<String>,
            access_token: Option<String>,
        }
        if res.status() != 200 {
            return Err(denied());
        }
        let reader = res.into_body().into_reader().take(MAX_MANIFEST);
        let t = Token::deserialize(&mut serde_json::Deserializer::from_reader(reader)).map_err(|_| denied())?;
        let token = [t.token, t.access_token].into_iter().flatten().find(|t| !t.is_empty()).ok_or_else(denied)?;
        self.auth = format!("Bearer {token}");
        Ok(())
    }

    fn status(&self, status: u16, what: &str) -> Errors {
        let msg = format!("{}: could not {what} (HTTP {status})", self.r.host);
        if status == 401 || status == 403 {
            fail(CODE_REGISTRY_AUTH, msg, LOGIN_FIX)
        } else {
            fail(CODE_REGISTRY, msg, "check the reference and the registry")
        }
    }

    fn get(&mut self, path: &str, limit: u64) -> Result<Vec<u8>, Errors> {
        let url = self.url(path)?;
        let (_, res) = self.request(Method::GET, &url, "", &[])?;
        let what = if path.starts_with("manifests/") { "get the manifest" } else { "get the blob" };
        let status = res.status().as_u16();
        let body = res.into_body().into_reader();
        if status != 200 {
            #[derive(Default, Deserialize)]
            #[serde(default)]
            struct Code {
                code: String,
            }
            #[derive(Default, Deserialize)]
            #[serde(default)]
            struct Body {
                errors: Vec<Code>,
            }
            let mut errs = self.status(status, what);
            let parsed = Body::deserialize(&mut serde_json::Deserializer::from_reader(body.take(MAX_MANIFEST))).unwrap_or_default();
            if let Some(c) = parsed.errors.first().filter(|c| ERROR_CODE.is_match(&c.code)) {
                errs[0].msg = format!("{} {}", errs[0].msg, c.code);
            }
            return Err(errs);
        }
        let mut b = Vec::new();
        body.take(limit + 1).read_to_end(&mut b)
            .map_err(|e| fail(CODE_REGISTRY, format!("{}: could not {what}: {e}", self.r.host), "try again"))?;
        if b.len() as u64 > limit {
            return Err(corrupt("the registry sent more bytes than expected"));
        }
        Ok(b)
    }

    fn upload(&mut self, blob: &[u8]) -> Result<(), Errors> {
        let digest = digest_of(blob);
        let url = self.url(&format!("blobs/{digest}"))?;
        if self.request(Method::HEAD, &url, "", &[])?.1.status() == 200 {
            return Ok(());
        }
        let start = self.url("blobs/uploads/")?;
        let (at, res) = self.request(Method::POST, &start, "", &[])?;
        if res.status() != 202 {
            return Err(self.status(res.status().as_u16(), "start an upload"));
        }
        let mut loc = res.headers().get("Location").and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty())
            .and_then(|v| at.join(v).ok()).filter(|u| self.secure(u))
            .ok_or_else(|| fail(CODE_REGISTRY, format!("{}: the upload location is missing or not HTTPS", self.r.host), "check the registry"))?;
        set_query(&mut loc, &[("digest", &digest)]);
        let (_, res) = self.request(Method::PUT, &loc, "application/octet-stream", blob)?;
        if res.status() != 201 {
            return Err(self.status(res.status().as_u16(), "upload a blob"));
        }
        Ok(())
    }
}

#[derive(Default)]
struct Credential {
    user: String,
    secret: String,
    refresh: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DockerAuth {
    auth: String,
    identitytoken: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DockerConfig {
    auths: Option<BTreeMap<String, DockerAuth>>,
    creds_store: String,
    cred_helpers: Option<BTreeMap<String, String>>,
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

fn helper_secret(helper: &str, server: &str) -> Option<Credential> {
    #[derive(Default, Deserialize)]
    #[serde(default, rename_all = "PascalCase")]
    struct Secret {
        username: String,
        secret: String,
    }
    let name = format!("docker-credential-{helper}{}", std::env::consts::EXE_SUFFIX);
    let program = std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(&name)).find(|p| p.is_file())?;
    if !program.is_absolute() {
        return None;
    }
    let mut child = std::process::Command::new(program).arg("get")
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null())
        .spawn().ok()?;
    let _ = child.stdin.take()?.write_all(server.as_bytes());
    let out = child.wait_with_output().ok().filter(|o| o.status.success())?;
    let h: Secret = serde_json::from_slice(&out.stdout).ok()?;
    match h.username.as_str() {
        _ if h.secret.is_empty() => None,
        "<token>" => Some(Credential { refresh: h.secret, ..Default::default() }),
        _ => Some(Credential { user: h.username, secret: h.secret, ..Default::default() }),
    }
}

fn credentials(host: &str) -> Credential {
    let (user, secret) = (env("RIZOME_REGISTRY_USERNAME"), env("RIZOME_REGISTRY_PASSWORD"));
    if !user.is_empty() && !secret.is_empty() {
        return Credential { user, secret, ..Default::default() };
    }
    docker_credentials(host).unwrap_or_default()
}

fn docker_credentials(host: &str) -> Option<Credential> {
    let mut dir = PathBuf::from(env("DOCKER_CONFIG"));
    if dir.as_os_str().is_empty() {
        let home = env("HOME");
        if home.is_empty() {
            return None;
        }
        dir = Path::new(&home).join(".docker");
    }
    let cfg: DockerConfig = serde_json::from_slice(&std::fs::read(dir.join("config.json")).ok()?).ok()?;
    let (host, server) = if host == "docker.io" { ("index.docker.io", "https://index.docker.io/v1/") } else { (host, host) };
    let helper = cfg.cred_helpers.as_ref().and_then(|h| h.get(host)).filter(|h| !h.is_empty()).unwrap_or(&cfg.creds_store);
    if !helper.is_empty() && !helper.contains(['/', '\\']) {
        if let Some(c) = helper_secret(helper, server) {
            return Some(c);
        }
    }
    cfg.auths?.into_iter().find_map(|(key, a)| {
        let k = key.split_once("://").map_or(key.as_str(), |(_, k)| k);
        if k.split('/').next() != Some(host) {
            return None;
        }
        if !a.identitytoken.is_empty() {
            return Some(Credential { refresh: a.identitytoken, ..Default::default() });
        }
        let raw = String::from_utf8(base64::engine::general_purpose::STANDARD.decode(a.auth).ok()?).ok()?;
        let (user, secret) = raw.split_once(':')?;
        Some(Credential { user: user.into(), secret: secret.into(), ..Default::default() })
    })
}

#[cfg(test)]
#[path = "oci_test.rs"]
mod tests;
