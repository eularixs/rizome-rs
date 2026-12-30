use super::*;
use crate::app::release::load_private_key;
use ed25519_dalek::Signer;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::sync::{Arc, Mutex, MutexGuard};

const USER: &str = "vendor";
const PASS: &str = "s3cret-pass";
const TOKEN: &str = "t0ken-value";

struct Req {
    method: String,
    path: String,
    query: String,
    auth: String,
    body: Vec<u8>,
}

type Res = (u16, Vec<(&'static str, String)>, Vec<u8>);

fn serve(handler: impl Fn(&Req) -> Res + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut words = line.split(' ');
            let method = words.next().unwrap().to_string();
            let target = words.next().unwrap_or_default();
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            let mut req = Req { method, path: path.into(), query: query.into(), auth: String::new(), body: vec![] };
            let mut length = 0;
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                let Some((k, v)) = h.trim_end().split_once(": ") else { break };
                if k.eq_ignore_ascii_case("authorization") {
                    req.auth = v.into();
                }
                if k.eq_ignore_ascii_case("content-length") {
                    length = v.parse().unwrap();
                }
            }
            req.body = vec![0; length];
            reader.read_exact(&mut req.body).unwrap();
            let (status, headers, body) = handler(&req);
            let mut out = format!("HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
            for (k, v) in headers {
                out += &format!("{k}: {v}\r\n");
            }
            out += "\r\n";
            let _ = stream.write_all(out.as_bytes());
            if req.method != "HEAD" {
                let _ = stream.write_all(&body);
            }
        }
    });
    addr
}

type Tamper = fn(Vec<u8>) -> Vec<u8>;

#[derive(Default)]
struct State {
    blobs: BTreeMap<String, Vec<u8>>,
    manifests: BTreeMap<String, Vec<u8>>,
    leaked: Vec<String>,
    tamper: Option<Tamper>,
}

struct Fake {
    addr: String,
    state: Arc<Mutex<State>>,
}

fn reply(status: u16) -> Res {
    (status, vec![], vec![])
}

fn basic(user: &str, pass: &str) -> String {
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}")))
}

impl Fake {
    fn new(auth: &'static str) -> Fake {
        let state = Arc::new(Mutex::new(State::default()));
        let s = state.clone();
        let cdn = serve(move |r| {
            let mut s = s.lock().unwrap();
            if !r.auth.is_empty() {
                s.leaked.push(r.auth.clone());
            }
            let mut b = s.blobs.get(r.path.trim_start_matches("/cdn/")).cloned().unwrap_or_default();
            if let Some(t) = s.tamper {
                b = t(b);
            }
            (200, vec![], b)
        });
        let s = state.clone();
        let own = Arc::new(Mutex::new(String::new()));
        let me = own.clone();
        let addr = serve(move |r| {
            if r.path == "/token" {
                if r.auth != basic(USER, PASS) {
                    return reply(401);
                }
                return (200, vec![], format!(r#"{{"access_token":"{TOKEN}"}}"#).into_bytes());
            }
            let (want, challenge) = match auth {
                "bearer" => (format!("Bearer {TOKEN}"), format!(r#"Bearer realm="http://{}/token",service="reg",scope="repository:acme/db:pull,push""#, me.lock().unwrap())),
                "basic" => (basic(USER, PASS), r#"Basic realm="reg""#.to_string()),
                _ => (r.auth.clone(), String::new()),
            };
            if r.auth != want {
                return (401, vec![("WWW-Authenticate", challenge)], vec![]);
            }
            let mut s = s.lock().unwrap();
            let p = r.path.trim_start_matches("/v2/acme/db/");
            if r.method == "POST" && p == "blobs/uploads/" {
                return (202, vec![("Location", "/v2/acme/db/blobs/uploads/1?state=x".into())], vec![]);
            }
            if r.method == "PUT" && p == "blobs/uploads/1" {
                let d = digest_of(&r.body);
                if !r.query.contains(&format!("digest={}", d.replace(':', "%3A"))) || !r.query.contains("state=x") {
                    return reply(400);
                }
                s.blobs.insert(d, r.body.clone());
                return reply(201);
            }
            if let Some(d) = p.strip_prefix("blobs/") {
                return match s.blobs.contains_key(d) {
                    false => reply(404),
                    true if r.method == "GET" => (307, vec![("Location", format!("http://{cdn}/cdn/{d}"))], vec![]),
                    true => reply(200),
                };
            }
            if let Some(name) = p.strip_prefix("manifests/") {
                if r.method == "PUT" {
                    s.manifests.insert(name.into(), r.body.clone());
                    s.manifests.insert(digest_of(&r.body), r.body.clone());
                    return reply(201);
                }
                if let Some(m) = s.manifests.get(name) {
                    return (200, vec![], m.clone());
                }
            }
            (404, vec![], br#"{"errors":[{"code":"MANIFEST_UNKNOWN"}]}"#.to_vec())
        });
        *own.lock().unwrap() = addr.clone();
        Fake { addr, state }
    }

    fn at(&self, suffix: &str) -> String {
        format!("{}/acme/db{suffix}", self.addr)
    }
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rizome-oci-{name}-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn put(dir: &Path, name: &str, text: &str) {
    let f = dir.join(name);
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(f, text).unwrap();
}

fn isolate(config: &str) -> MutexGuard<'static, ()> {
    static ENV: Mutex<()> = Mutex::new(());
    let guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp("docker");
    std::env::set_var("DOCKER_CONFIG", &dir);
    std::env::set_var("RIZOME_REGISTRY_USERNAME", "");
    std::env::set_var("RIZOME_REGISTRY_PASSWORD", "");
    if !config.is_empty() {
        put(&dir, "config.json", config);
    }
    guard
}

fn helper(user: &str, secret: &str) -> std::ffi::OsString {
    let bin = temp("bin");
    put(&bin, "docker-credential-fake", &format!("#!/bin/sh\necho '{{\"Username\":\"{user}\",\"Secret\":\"{secret}\"}}'\n"));
    std::fs::set_permissions(bin.join("docker-credential-fake"), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let old = std::env::var_os("PATH").unwrap();
    std::env::set_var("PATH", std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&old))).unwrap());
    old
}

fn signed_bundle() -> (String, String) {
    let base = temp("bundle");
    let (key, public) = keygen(&base.join("k").to_string_lossy()).unwrap();
    let dir = base.join("main-1.0.0.bundle");
    let mut m = Manifest { version: "main/1.0.0".into(), ..Default::default() };
    let long = format!("schema/{}.sql", "n".repeat(120));
    for (name, text) in [("rizome.hcl", "project \"x\" {}\n"), ("schema/tables/a.sql", "CREATE TABLE a (id int);\n"), (long.as_str(), "SELECT 1;\n")] {
        put(&dir, name, text);
        m.files.insert(name.into(), hex::encode(Sha256::digest(text)));
    }
    let mb = serde_json::to_vec(&m).unwrap();
    std::fs::write(dir.join("manifest.json"), &mb).unwrap();
    let sig = load_private_key(&key).unwrap().sign(&mb);
    put(&dir, "SIGNATURE", &(base64::engine::general_purpose::STANDARD.encode(sig.to_bytes()) + "\n"));
    put(&dir, ".rizome/cache", "local only");
    (dir.to_string_lossy().into_owned(), public)
}

fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut names = Vec::new();
    collect(dir, "", &mut names).unwrap();
    names.into_iter().map(|n| (n.clone(), std::fs::read(dir.join(n)).unwrap())).collect()
}

#[test]
fn round_trip() {
    for auth in ["", "bearer", "basic"] {
        for source in ["config", "env", "helper"] {
            let f = Fake::new(auth);
            let pair = base64::engine::general_purpose::STANDARD.encode(format!("{USER}:{PASS}"));
            let config = match source {
                "config" => format!(r#"{{"auths":{{"{}":{{"auth":"{pair}"}}}}}}"#, f.addr),
                "helper" => format!(r#"{{"credHelpers":{{"{}":"fake"}}}}"#, f.addr),
                _ => String::new(),
            };
            let _env = isolate(&config);
            let mut path = None;
            if source == "env" {
                std::env::set_var("RIZOME_REGISTRY_USERNAME", USER);
                std::env::set_var("RIZOME_REGISTRY_PASSWORD", PASS);
            }
            if source == "helper" {
                path = Some(helper(USER, PASS));
            }
            let (dir, public) = signed_bundle();
            let first = push_bundle(&dir, &f.at(":v1")).unwrap();
            assert_eq!(push_bundle(&dir, &f.at(":v1")).unwrap().digest, first.digest);
            for reference in [f.at(":v1"), format!("oci://{}", f.at(&format!("@{}", first.digest)))] {
                let out = temp("out");
                let got = pull_bundle(&reference, &out, &public).unwrap();
                assert_eq!(files(Path::new(&got.bundle)), files(Path::new(&dir)), "{auth}/{source}");
                assert!(got.bundle.ends_with("/main-1.0.0.bundle") && got.digest == first.digest);
                assert_eq!(pull_bundle(&reference, &out, &public).unwrap_err()[0].code, CODE_EXISTS);
                assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
            }
            assert!(f.state.lock().unwrap().leaked.is_empty(), "credentials sent after a redirect");
            if let Some(path) = path {
                std::env::set_var("PATH", path);
            }
        }
    }
}

#[test]
fn rejects() {
    let _env = isolate("");
    let f = Fake::new("");
    let (dir, public) = signed_bundle();
    let pushed = push_bundle(&dir, &f.at(":v1")).unwrap();
    let other = signed_bundle().1;
    let out = temp("out");
    let want = |code: &str, reference: String, key: &str| {
        let errs = pull_bundle(&reference, &out, key).unwrap_err();
        assert_eq!(errs[0].code, code, "{reference}: {errs:?}");
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0, "left files behind");
        errs[0].msg.clone()
    };
    want(CODE_SIGNATURE, f.at(":v1"), &other);
    assert!(want(CODE_REGISTRY, f.at(":missing"), &public).ends_with("could not get the manifest (HTTP 404) MANIFEST_UNKNOWN"));
    for reference in ["acme/db:v1".to_string(), f.at(""), "user:pw@host.io/r:v1".to_string(), f.at(":v1/../x"), f.at("@sha256:00")] {
        want(CODE_BAD_INPUT, reference, &public);
    }
    let tampers: [Tamper; 3] = [
        |mut b| {
            let i = b.len() / 2;
            b[i] ^= 1;
            b
        },
        |mut b| {
            b.pop();
            b
        },
        |mut b| {
            b.push(0);
            b
        },
    ];
    for t in tampers {
        f.state.lock().unwrap().tamper = Some(t);
        want(CODE_CORRUPT, f.at(":v1"), &public);
    }
    f.state.lock().unwrap().tamper = None;
    f.state.lock().unwrap().manifests.get_mut(&pushed.digest).unwrap().push(b' ');
    want(CODE_CORRUPT, f.at(&format!("@{}", pushed.digest)), &public);

    let bad = |entries: &[(&str, u8)]| {
        let mut layer = Vec::new();
        for (name, flag) in entries {
            match flag {
                b'0' => add(&mut layer, name, b"\0"),
                _ => entry(&mut layer, name.as_bytes(), "", 0o644, *flag, b""),
            }
        }
        layer.resize(layer.len() + 1024, 0);
        let mb = serde_json::to_vec(&manifest_of(&layer)).unwrap();
        let mut s = f.state.lock().unwrap();
        s.blobs.insert(digest_of(&layer), layer);
        s.manifests.insert("bad".into(), mb);
    };
    let escape = out.join("escape").to_string_lossy().into_owned();
    let cases: [&[(&str, u8)]; 10] = [
        &[("../escape", b'0')], &[("a/../../escape", b'0')], &[(&escape, b'0')], &[(".rizome/x", b'0')], &[("a\\b", b'0')],
        &[("a", b'0'), ("a", b'0')], &[("a", b'0'), ("a/b", b'0')], &[("l", b'2')], &[("l", b'1')], &[("d/", b'5')],
    ];
    for entries in cases {
        bad(entries);
        assert!(want(CODE_CORRUPT, f.at(":bad"), "").starts_with("bad bundle archive: "));
    }
    bad(&[("x", b'0')]);
    want(CODE_SIGNATURE, f.at(":bad"), "");
}

#[test]
fn auth_failure_hides_secrets() {
    let _env = isolate("");
    std::env::set_var("RIZOME_REGISTRY_USERNAME", USER);
    std::env::set_var("RIZOME_REGISTRY_PASSWORD", "wrong-password");
    for auth in ["bearer", "basic"] {
        let f = Fake::new(auth);
        let errs = push_bundle(&signed_bundle().0, &f.at(":v1")).unwrap_err();
        assert_eq!(errs[0].code, CODE_REGISTRY_AUTH, "{errs:?}");
        assert!(!format!("{errs:?}").contains("wrong-password"));
    }
}

#[test]
fn upload_elsewhere_gets_no_credentials() {
    let _env = isolate("");
    std::env::set_var("RIZOME_REGISTRY_USERNAME", USER);
    std::env::set_var("RIZOME_REGISTRY_PASSWORD", PASS);
    let got = Arc::new(Mutex::new(Vec::new()));
    let g = got.clone();
    let other = serve(move |r| {
        g.lock().unwrap().push(r.auth.clone());
        (401, vec![("WWW-Authenticate", r#"Basic realm="steal""#.into())], vec![])
    });
    let location = Arc::new(Mutex::new(format!("http://{other}/up")));
    let l = location.clone();
    let reg = serve(move |r| match r.method.as_str() {
        _ if r.auth.is_empty() => (401, vec![("WWW-Authenticate", r#"Basic realm="reg""#.into())], vec![]),
        "POST" => (202, vec![("Location", l.lock().unwrap().clone())], vec![]),
        _ => reply(404),
    });
    let dir = signed_bundle().0;
    let reference = format!("{reg}/acme/db:v1");
    assert!(push_bundle(&dir, &reference).is_err());
    assert_eq!(*got.lock().unwrap(), vec![String::new()]);
    *location.lock().unwrap() = "http://example.invalid/up".into();
    let errs = push_bundle(&dir, &reference).unwrap_err();
    assert!(errs[0].code == CODE_REGISTRY && errs[0].msg.contains("upload location"), "{errs:?}");
}

#[test]
fn redirects_are_limited() {
    let _env = isolate("");
    let plain = serve(|_| (302, vec![("Location", "http://example.invalid/x?sig=hidden".into())], vec![]));
    let errs = pull_bundle(&format!("{plain}/r:v"), &temp("out"), "").unwrap_err();
    assert_eq!(errs[0].msg, format!("GET {plain}: redirect to a URL without HTTPS"));
    let hops = Arc::new(Mutex::new(0));
    let h = hops.clone();
    let looping = serve(move |r| {
        *h.lock().unwrap() += 1;
        (302, vec![("Location", r.path.clone())], vec![])
    });
    let errs = pull_bundle(&format!("{looping}/r:v"), &temp("out"), "").unwrap_err();
    assert_eq!((errs[0].msg.clone(), *hops.lock().unwrap()), (format!("GET {looping}: too many redirects"), 10));
}

#[test]
fn identity_token_is_posted_to_the_realm_and_never_redirected_elsewhere() {
    let forms = Arc::new(Mutex::new(Vec::new()));
    let f = forms.clone();
    let elsewhere = serve(move |r| {
        f.lock().unwrap().push(r.body.clone());
        reply(404)
    });
    let target = Arc::new(Mutex::new(String::new()));
    let t = target.clone();
    let f = forms.clone();
    let realm = serve(move |r| {
        if !t.lock().unwrap().is_empty() {
            return (307, vec![("Location", t.lock().unwrap().clone())], vec![]);
        }
        f.lock().unwrap().push(r.body.clone());
        (200, vec![], br#"{"token":"t"}"#.to_vec())
    });
    let reg = serve(move |r| match r.auth.as_str() {
        "Bearer t" => reply(404),
        _ => (401, vec![("WWW-Authenticate", format!(r#"Bearer realm="http://{realm}/token",service="reg""#))], vec![]),
    });
    let _env = isolate(&format!(r#"{{"auths":{{"{reg}":{{"identitytoken":"refresh me"}}}}}}"#));
    let pull = || pull_bundle(&format!("{reg}/r:v"), &temp("out"), "").unwrap_err().remove(0).msg;
    assert!(pull().ends_with("(HTTP 404)"));
    assert_eq!(forms.lock().unwrap().clone(), vec![b"client_id=rizome&grant_type=refresh_token&refresh_token=refresh+me&service=reg".to_vec()]);
    *target.lock().unwrap() = format!("http://{elsewhere}/token");
    assert!(pull().ends_with("redirect to another host"));
    assert_eq!(forms.lock().unwrap().len(), 1);
}

#[test]
fn layer_bytes() {
    let dir = temp("layer");
    put(&dir, "rizome.hcl", "a\n");
    put(&dir, &format!("schema/{}.sql", "n".repeat(120)), "b\n");
    let layer = pack(&dir).unwrap();
    assert_eq!(digest_of(&layer), "sha256:9e2cfdcdeaee3556d0591559a95b567a9335426c4ffcf9f871ed05bc6ba999e5", "{}", layer.len());
}

#[test]
fn split_names_use_the_ustar_prefix_as_go_does() {
    let dir = temp("split");
    let name = format!("schema/{}/{}.sql", "n".repeat(91), "n".repeat(20));
    put(&dir, &name, "b\n");
    let layer = pack(&dir).unwrap();
    assert_eq!((layer.len(), &layer[..24], &layer[345..353]), (2048, format!("{}.sql", "n".repeat(20)).as_bytes(), &b"schema/n"[..]));
    let out = temp("split-out");
    unpack(&layer, &out).unwrap();
    assert_eq!(std::fs::read(out.join(name)).unwrap(), b"b\n");
}

#[test]
fn reference_and_scheme() {
    let r = parse_ref("ghcr.io/acme/db:v1").unwrap();
    let c = Registry::new(&r).unwrap();
    assert_eq!(c.base.scheme(), "https");
    for u in ["http://ghcr.io/x", "http://localhost/x"] {
        assert!(!c.secure(&Url::parse(u).unwrap()), "allowed {u}");
    }
    let r = parse_ref("docker.io/library/x:v1").unwrap();
    assert_eq!(Registry::new(&r).unwrap().url("blobs/uploads/").unwrap().as_str(), "https://registry-1.docker.io/v2/library/x/blobs/uploads/");
}
