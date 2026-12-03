use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Output},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

struct Fixture {
    root: PathBuf,
    base: String,
    requests: Arc<Mutex<Vec<reqwest::Url>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

fn file_info() -> Value {
    json!({"id":"file-id", "name":"film.mkv", "medias":[
        {"media_name":"720p", "link":{"url":"https://example.invalid/720"}},
        {"is_origin":true, "link":{"url":"https://example.invalid/original"}, "video":{"height":2160}},
        {"media_name":"Full HD", "video":{"height":1080}, "link":{"url":"https://example.invalid/1080"}},
        {"media_name":"4K", "need_more_quota":true, "link":{"url":"https://example.invalid/blocked"}}
    ]})
}

impl Fixture {
    fn new(info: Value, events: Value, player: bool) -> Self {
        Self::with_subtitles(
            info,
            events,
            player,
            json!({"files":[{"id":"file-id","name":"film.mkv","kind":"drive#file"}]}),
            json!({}),
        )
    }

    fn with_subtitles(
        mut info: Value,
        events: Value,
        player: bool,
        listing: Value,
        subtitles: Value,
    ) -> Self {
        static NEXT_ROOT: AtomicUsize = AtomicUsize::new(0);
        let root = loop {
            let sequence = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("pikpaktui-play-{}-{sequence}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => break path,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!(
                    "cannot allocate test directory '{}': {error}",
                    path.display()
                ),
            }
        };
        let mut settings = json!({"update_check":"off", "playback_quality":"720p"});
        if player {
            // A harmless child prints its arguments, allowing selection and
            // title expansion to be checked without a media player or network.
            settings["player"] = json!(if cfg!(windows) {
                "cmd.exe /d /c echo"
            } else {
                "echo"
            });
            settings["player_args"] = json!([
                "--force-media-title={name}",
                "--cloud-path={path}",
                "--cloud-id={id}"
            ]);
        }
        std::fs::write(
            root.join("config.toml"),
            toml::to_string(&settings).unwrap(),
        )
        .unwrap();
        std::fs::write(root.join("session.json"), json!({
            "access_token":"test-access", "refresh_token":"test-refresh", "expires_at_unix":4102444800_i64
        }).to_string()).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        if let Some(path) = info["web_content_link"]
            .as_str()
            .filter(|path| path.starts_with('/'))
        {
            info["web_content_link"] = json!(format!("{base}{path}"));
        }
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let captured = Arc::clone(&requests);
        let stopped = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("accept: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut bytes = Vec::new();
                while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                    let mut buffer = [0; 4096];
                    let length = stream.read(&mut buffer).unwrap();
                    assert_ne!(length, 0, "request ended before headers");
                    bytes.extend_from_slice(&buffer[..length]);
                }
                let headers = String::from_utf8_lossy(&bytes);
                let mut first = headers.lines().next().unwrap().split_whitespace();
                assert_eq!(first.next(), Some("GET"));
                let url = reqwest::Url::parse(&format!("http://fixture{}", first.next().unwrap()))
                    .unwrap();
                if url.path() == "/media/notes.txt" {
                    captured.lock().unwrap().push(url);
                    assert!(
                        headers
                            .lines()
                            .any(|line| line.eq_ignore_ascii_case("range: bytes=0-4"))
                    );
                    write!(stream, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-4/5\r\nContent-Length: 5\r\nConnection: close\r\n\r\nnotes").unwrap();
                    continue;
                }
                let body = match url.path() {
                    "/drive/v1/events" => events.clone(),
                    "/drive/v1/files" => listing.clone(),
                    "/drive/v1/files/file-id" | "/drive/v1/files/latest-id" => info.clone(),
                    path if subtitles.get(path).is_some() => subtitles[path].clone(),
                    path => panic!("unexpected API request: {path}"),
                }
                .to_string();
                captured.lock().unwrap().push(url);
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
            }
        });
        Self {
            root,
            base,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn set_player_args(&self, args: &[&str]) {
        self.set_config("player_args", json!(args));
    }

    fn set_config(&self, key: &str, value: Value) {
        let path = self.root.join("config.toml");
        let mut settings: Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        settings[key] = value;
        std::fs::write(path, toml::to_string(&settings).unwrap()).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_command("play", args)
    }

    fn run_command(&self, subcommand: &str, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_pikpaktui"));
        command
            .arg(subcommand)
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("PIKPAKTUI_CONFIG_DIR", &self.root)
            .env("HOME", &self.root)
            .env("USERPROFILE", &self.root)
            .env("APPDATA", &self.root)
            .env("LOCALAPPDATA", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join(".config"))
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("PIKPAK_DRIVE_BASE_URL", &self.base)
            .env("PIKPAK_AUTH_BASE_URL", &self.base);
        #[cfg(windows)]
        for name in ["SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command.output().unwrap()
    }

    fn success(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let joined = self.handle.take().unwrap().join();
        std::fs::remove_dir_all(&self.root).unwrap();
        if !thread::panicking() {
            joined.unwrap();
        }
    }
}

#[test]
fn default_uses_saved_tui_preference_and_explicit_quality_overrides_it() {
    let fixture = Fixture::new(file_info(), json!({"events":[]}), true);
    for (args, url) in [
        (vec!["/film.mkv"], "https://example.invalid/720"),
        (
            vec!["/film.mkv", "original"],
            "https://example.invalid/original",
        ),
        (vec!["/film.mkv", "1080"], "https://example.invalid/1080"),
        (vec!["/film.mkv", "1080p"], "https://example.invalid/1080"),
        (vec!["/film.mkv", "2"], "https://example.invalid/720"),
    ] {
        let output = fixture.success(&args);
        assert!(output.contains(url), "{output}");
        assert!(output.contains("--force-media-title=film.mkv"), "{output}");
        assert!(output.contains("--cloud-path=/film.mkv"), "{output}");
        assert!(output.contains("--cloud-id=file-id"), "{output}");
    }
}

#[test]
fn listing_does_not_require_a_player_and_includes_unavailable_streams() {
    let fixture = Fixture::new(file_info(), json!({"events":[]}), false);
    for flag in ["--list-qualities", "-l"] {
        let output = fixture.success(&["/film.mkv", flag]);
        assert!(output.contains("1. Original"), "{output}");
        assert!(output.contains("2. 720p"), "{output}");
        assert!(output.contains("Full HD"), "{output}");
        assert!(
            output.contains("additional playback quota required"),
            "{output}"
        );
        assert!(!output.contains("https://"), "{output}");
    }
}

#[test]
fn latest_searches_only_the_events_first_page_and_preserves_file_context() {
    let fixture = Fixture::new(
        file_info(),
        json!({"next_page_token":"unused", "events":[
            {"type":"TYPE_PLAY", "file_id":"not-an-addition", "file_name":"played.mp4"},
            {"type":"TYPE_UPLOAD", "file_id":"document", "file_name":"notes.txt"},
            {"type":"TYPE_RESTORE", "id":"event-id", "file_id":"latest-id", "file_name":"old name.mkv",
             "reference_resource":{"id":"latest-id", "kind":"drive#file", "name":"old name.mkv", "mime_type":"video/x-matroska"}},
            {"type":"TYPE_UPLOAD", "file_id":"older-id", "file_name":"older.mp4"}
        ]}),
        true,
    );
    fixture.set_player_args(&[
        "--force-media-title={name}",
        "--cloud-path={path}",
        "--cloud-id={id}",
        "--sub-file={subtitle_urls}",
    ]);
    for (args, url) in [
        (vec!["--latest"], "https://example.invalid/720"),
        (vec!["--latest", "1080p"], "https://example.invalid/1080"),
    ] {
        let output = fixture.success(&args);
        assert!(output.contains(url), "{output}");
        assert!(!output.contains("--sub-file="), "{output}");
        assert!(output.contains("--force-media-title=film.mkv"), "{output}");
        assert!(
            output.contains("--cloud-path= --cloud-id=latest-id"),
            "{output}"
        );
    }
    assert!(
        fixture
            .success(&["--latest", "-l"])
            .contains("Available qualities for 'film.mkv'")
    );
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    for pair in requests.as_chunks::<2>().0 {
        assert_eq!(pair[0].path(), "/drive/v1/events");
        assert!(
            pair[0]
                .query_pairs()
                .any(|(key, value)| key == "limit" && value == "100")
        );
        assert!(!pair[0].query_pairs().any(|(key, _)| key == "page_token"));
        assert_eq!(pair[1].path(), "/drive/v1/files/latest-id");
    }
}

#[test]
fn latest_listing_without_a_player_and_no_video_errors_are_explicit() {
    let fixture = Fixture::new(
        file_info(),
        json!({"events":[
            {"type":"TYPE_UPLOAD", "file_id":"latest-id", "file_name":"film.mkv"}
        ]}),
        false,
    );
    assert!(
        fixture
            .success(&["--latest", "--list-qualities"])
            .contains("Original")
    );

    let empty = Fixture::new(
        file_info(),
        json!({"events":[], "next_page_token":"do-not-follow"}),
        true,
    );
    let output = empty.run(&["--latest"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("first 100 events"));
    assert_eq!(empty.requests.lock().unwrap().len(), 1);
}

#[test]
fn download_latest_uses_newest_file_and_the_existing_verified_transfer() {
    let fixture = Fixture::new(
        json!({"id":"latest-id", "name":"renamed.txt", "size":"5",
            "web_content_link":"/media/notes.txt", "hash":"605B9A238B144A9D5E6D8C08558960EC65BBB981"}),
        json!({"next_page_token":"unused", "events":[
            {"type":"TYPE_PLAY", "file_id":"played", "file_name":"played.mp4"},
            {"type":"TYPE_CREATE", "reference_resource":{"id":"folder", "kind":"drive#folder"}},
            {"type":"TYPE_UPLOAD", "file_id":"latest-id", "file_name":"old.txt"},
            {"type":"TYPE_COPY", "file_id":"older-video", "file_name":"older.mp4"}
        ]}),
        false,
    );
    let help = fixture.run_command("download", &["--help"]);
    assert!(String::from_utf8_lossy(&help.stdout).contains("Newest added file"));
    let conflicting = fixture.run_command("download", &["--latest", "any", "/older.mp4"]);
    assert!(!conflicting.status.success());
    assert!(String::from_utf8_lossy(&conflicting.stderr).contains("replaces the source path"));
    assert!(fixture.requests.lock().unwrap().is_empty());

    let preview = fixture.run_command(
        "download",
        &["--latest=document", "-n", "-J", "-o", "test.txt"],
    );
    assert!(preview.status.success(), "{:?}", preview);
    let report: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(report["files"][0]["id"], "latest-id");
    assert_eq!(report["files"][0]["destination"], "test.txt");
    assert_eq!(report["files"][0]["status"], "dry-run");
    assert!(!fixture.root.join("test.txt").exists());

    let output = fixture.run_command("download", &["--latest", "--verify", "-J", "-t", "out"]);
    assert!(output.status.success(), "{:?}", output);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["files"][0]["source"], "--latest");
    assert_eq!(report["files"][0]["verification"], "verified");
    assert_eq!(
        std::fs::read(fixture.root.join("out/renamed.txt")).unwrap(),
        b"notes"
    );

    let requests = fixture.requests.lock().unwrap();
    assert_eq!(
        requests.iter().map(reqwest::Url::path).collect::<Vec<_>>(),
        vec![
            "/drive/v1/events",
            "/drive/v1/files/latest-id",
            "/drive/v1/events",
            "/drive/v1/files/latest-id",
            "/media/notes.txt"
        ]
    );
    for request in requests
        .iter()
        .filter(|url| url.path() == "/drive/v1/events")
    {
        assert!(
            request
                .query_pairs()
                .any(|(key, value)| key == "limit" && value == "100")
        );
        assert!(!request.query_pairs().any(|(key, _)| key == "page_token"));
    }
}

#[test]
fn download_latest_accepts_an_optional_category_in_both_forms() {
    let fixture = Fixture::new(
        file_info(),
        json!({"next_page_token":"unused", "events":[
            {"type":"TYPE_UPLOAD", "file_id":"document-id", "file_name":"newer.txt"},
            {"type":"TYPE_COPY", "file_id":"file-id", "file_name":"film.mkv"}
        ]}),
        false,
    );
    for args in [
        vec!["--latest", "video", "-n", "-J"],
        vec!["--latest=VIDEO", "-n", "-J"],
    ] {
        let preview = fixture.run_command("download", &args);
        assert!(preview.status.success(), "{preview:?}");
        let report: Value = serde_json::from_slice(&preview.stdout).unwrap();
        assert_eq!(report["files"][0]["id"], "file-id");
    }

    let missing = fixture.run_command("download", &["--latest", "image", "-n", "-J"]);
    assert!(!missing.status.success());
    let report: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert!(
        report["files"][0]["error"]
            .as_str()
            .unwrap()
            .contains("first 100 events")
    );

    let bad_category = fixture.run_command("download", &["--latest=unknown", "-n"]);
    assert!(!bad_category.status.success());
    assert!(String::from_utf8_lossy(&bad_category.stderr).contains("unknown --latest category"));
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(
        !requests
            .iter()
            .any(|url| url.query_pairs().any(|(key, _)| key == "page_token"))
    );
}

#[test]
fn saved_original_preference_falls_back_and_explicit_original_respects_restrictions() {
    let mut blocked = file_info();
    blocked["medias"][1]["need_more_quota"] = json!(true);
    let mut missing = file_info();
    missing["medias"].as_array_mut().unwrap().remove(1);
    for (info, error) in [
        (blocked, "additional playback quota required"),
        (missing, "no stream matching 'original'"),
    ] {
        let fixture = Fixture::new(info, json!({"events":[]}), true);
        fixture.set_config("playback_quality", json!("original"));
        assert!(
            fixture
                .success(&["/film.mkv"])
                .contains("https://example.invalid/1080")
        );
        let output = fixture.run(&["/film.mkv", "original"]);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(error));
        assert!(
            fixture
                .success(&["/film.mkv", "720p"])
                .contains("https://example.invalid/720")
        );
    }
}

#[test]
fn help_and_invalid_arguments_do_not_access_the_api() {
    let fixture = Fixture::new(file_info(), json!({"events":[]}), false);
    let help = fixture.success(&["--help"]);
    assert!(help.contains("--latest"));
    assert!(help.contains("--list-qualities"));
    assert!(help.contains("saved TUI playback preference"));
    assert!(!help.contains("--quality"));
    for args in [
        vec![],
        vec!["--quality", "1080"],
        vec!["--latest", "/film.mkv"],
        vec!["/film.mkv", "-l", "1080"],
    ] {
        let output = fixture.run(&args);
        assert!(!output.status.success(), "accepted {args:?}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("no player configured"));
    }
    assert!(fixture.requests.lock().unwrap().is_empty());
}

fn subtitle_listing() -> Value {
    json!({"files":[
        {"id":"file-id", "name":"film.mkv", "kind":"drive#file"},
        {"id":"zh", "name":"film.zh.ass", "kind":"drive#file"},
        {"id":"ass", "name":"film.ass", "kind":"drive#file"},
        {"id":"ass", "name":"film.ass", "kind":"drive#file"},
        {"id":"other", "name":"film2.ass", "kind":"drive#file"},
        {"id":"text", "name":"film.zh.txt", "kind":"drive#file"},
        {"id":"folder", "name":"film.en.ass", "kind":"drive#folder"}
    ]})
}

#[test]
fn subtitle_urls_reuse_the_directory_listing_and_resolve_only_matching_files() {
    let fixture = Fixture::with_subtitles(
        file_info(),
        json!({"events":[]}),
        true,
        subtitle_listing(),
        json!({
            "/drive/v1/files/ass": {"name":"film.ass", "web_content_link":"https://example.invalid/sub-ass"},
            "/drive/v1/files/zh": {"name":"film.zh.ass", "links":{"application/octet-stream":{"url":"https://example.invalid/sub-zh"}}}
        }),
    );
    fixture.set_player_args(&["--title={name}", "--sub-file={subtitle_urls}"]);
    let output = fixture.success(&["/film.mkv"]);
    assert!(output.contains("--title=film.mkv"), "{output}");
    assert!(
        output.contains(
            "--sub-file=https://example.invalid/sub-ass --sub-file=https://example.invalid/sub-zh"
        ),
        "{output}"
    );
    assert!(
        output.contains("-- https://example.invalid/720"),
        "{output}"
    );
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(
        requests.iter().map(|url| url.path()).collect::<Vec<_>>(),
        vec![
            "/drive/v1/files",
            "/drive/v1/files/file-id",
            "/drive/v1/files/ass",
            "/drive/v1/files/zh",
        ]
    );
}

#[test]
fn subtitle_lookup_is_opt_in_and_is_skipped_when_listing_qualities() {
    let fixture = Fixture::with_subtitles(
        file_info(),
        json!({"events":[]}),
        true,
        subtitle_listing(),
        json!({}),
    );
    assert!(
        fixture
            .success(&["/film.mkv"])
            .contains("https://example.invalid/720")
    );
    fixture.set_player_args(&["--sub-file={subtitle_urls}"]);
    assert!(
        fixture
            .success(&["/film.mkv", "-l"])
            .contains("Available qualities")
    );
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(
        requests.iter().map(|url| url.path()).collect::<Vec<_>>(),
        vec![
            "/drive/v1/files",
            "/drive/v1/files/file-id",
            "/drive/v1/files",
            "/drive/v1/files/file-id",
        ]
    );
}

#[test]
fn absent_or_unavailable_subtitles_do_not_prevent_playback_or_emit_empty_arguments() {
    for (listing, subtitles) in [
        (
            json!({"files":[{"id":"file-id","name":"film.mkv","kind":"drive#file"}]}),
            json!({}),
        ),
        (
            subtitle_listing(),
            json!({
                "/drive/v1/files/ass": {"error":"not_found"},
                "/drive/v1/files/zh": {"name":"film.zh.ass", "web_content_link":""}
            }),
        ),
    ] {
        let fixture =
            Fixture::with_subtitles(file_info(), json!({"events":[]}), true, listing, subtitles);
        fixture.set_player_args(&["--sub-file={subtitle_urls}"]);
        let output = fixture.success(&["/film.mkv"]);
        assert!(!output.contains("--sub-file="), "{output}");
        assert!(
            output.contains("-- https://example.invalid/720"),
            "{output}"
        );
        assert_eq!(
            fixture
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|url| url.path() == "/drive/v1/files")
                .count(),
            1
        );
    }
}

#[test]
fn subtitle_lookup_continues_after_a_failed_candidate_and_deduplicates_urls() {
    let mut listing = subtitle_listing();
    listing["files"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"en", "name":"film.en.srt", "kind":"drive#file"}));
    for ass in [
        json!({"error":"unavailable"}),
        json!({"name":"film.ass", "web_content_link":"https://example.invalid/sub"}),
    ] {
        let fixture = Fixture::with_subtitles(
            file_info(),
            json!({"events":[]}),
            true,
            listing.clone(),
            json!({
                "/drive/v1/files/ass": ass,
                "/drive/v1/files/en": {"name":"film.en.srt", "web_content_link":"https://example.invalid/sub"},
                "/drive/v1/files/zh": {"name":"film.zh.ass", "web_content_link":"https://example.invalid/sub"}
            }),
        );
        fixture.set_player_args(&["--sub-file={subtitle_urls}"]);
        let output = fixture.success(&["/film.mkv"]);
        assert_eq!(
            output
                .matches("--sub-file=https://example.invalid/sub")
                .count(),
            1,
            "{output}"
        );
        assert_eq!(fixture.requests.lock().unwrap().len(), 5);
    }
}
