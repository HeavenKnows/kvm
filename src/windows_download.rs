//! Shared curl settings for Windows update checks and HTTPS release downloads.
use std::{fs, path::Path, process::Command, time::Duration};

pub const MAX_BYTES: u64 = 250_000_000;

#[cfg(windows)]
fn system_proxy() -> Option<(String, String)> {
    use windows_sys::Win32::{
        Foundation::GlobalFree,
        Networking::WinHttp::{
            WinHttpGetIEProxyConfigForCurrentUser, WINHTTP_CURRENT_USER_IE_PROXY_CONFIG,
        },
    };

    // WinHTTP returns independently allocated, NUL-terminated UTF-16 strings.
    unsafe fn copy(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }

    let mut cfg = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG::default();
    unsafe {
        if WinHttpGetIEProxyConfigForCurrentUser(&mut cfg) == 0 {
            return None;
        }
        let settings = (copy(cfg.lpszProxy), copy(cfg.lpszProxyBypass));
        for ptr in [cfg.lpszProxy, cfg.lpszProxyBypass, cfg.lpszAutoConfigUrl] {
            if !ptr.is_null() {
                GlobalFree(ptr.cast());
            }
        }
        Some(settings)
    }
}

fn apply_proxy(
    cmd: &mut Command,
    servers: &str,
    bypass: &str,
    has_env: impl Fn(&str) -> bool,
) -> &'static str {
    if has_env("HTTPS_PROXY") || has_env("ALL_PROXY") {
        return "环境变量代理";
    }
    // "https=" describes the destination protocol. The proxy itself normally
    // speaks HTTP CONNECT, even for HTTPS destinations.
    let entries = servers.split(';').map(str::trim).filter(|s| !s.is_empty());
    let proxy = entries
        .clone()
        .filter_map(|s| s.split_once('='))
        .find(|(scheme, _)| scheme.trim().eq_ignore_ascii_case("https"))
        .map(|(_, value)| value.trim())
        .or_else(|| entries.into_iter().find(|s| !s.contains('=')));
    let Some(proxy) = proxy.filter(|s| !s.is_empty()) else {
        return "未读取到代理配置";
    };
    cmd.env("HTTPS_PROXY", proxy);

    // GitHub and its asset hosts are fully qualified. Translate common
    // Windows bypass patterns to curl's comma-separated domain suffixes.
    let exclusions = bypass
        .split([';', ' ', ','])
        .map(str::trim)
        .map(|s| s.strip_prefix("*.").unwrap_or(s))
        .filter(|s| !s.is_empty() && !s.starts_with('<') && (*s == "*" || !s.contains('*')))
        .collect::<Vec<_>>()
        .join(",");
    if !exclusions.is_empty() && !has_env("NO_PROXY") {
        cmd.env("NO_PROXY", exclusions);
    }
    "Windows 系统代理"
}

// This describes the configuration only. Bypass rules and proxy routing
// may still direct an individual request to a different route.
pub fn curl() -> (Command, &'static str) {
    let mut cmd = Command::new(if cfg!(windows) { "curl.exe" } else { "curl" });
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    // Read on every request so toggling the system proxy needs no restart.
    #[cfg(windows)]
    let (servers, bypass) = system_proxy().unwrap_or_default();
    #[cfg(not(windows))]
    let (servers, bypass) = (String::new(), String::new());
    let source = apply_proxy(&mut cmd, &servers, &bypass, |key| {
        std::env::var_os(key).is_some_and(|v| !v.is_empty())
    });
    cmd.args([
        "--disable",
        "--fail",
        "--location",
        "--silent",
        "--show-error",
        "--connect-timeout",
        "15",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--header",
        "User-Agent: kvm-windows-updater",
    ]);
    (cmd, source)
}

#[derive(Debug)]
pub enum Failure {
    Interrupted(String),
    Restart(String),
    Fatal(String),
}

fn asset_request(url: &str, part: &Path, resume: bool) -> (Command, &'static str) {
    let (mut cmd, source) = curl();
    cmd.args([
        "--speed-time",
        "60",
        "--speed-limit",
        "1",
        "--max-filesize",
        &MAX_BYTES.to_string(),
        "--write-out",
        "%{http_code}",
    ]);
    if resume {
        cmd.args(["--continue-at", "-"]);
    }
    cmd.arg("--output").arg(part).arg(url);
    (cmd, source)
}

pub fn fetch(url: &str, part: &Path, resume: bool) -> Result<(), Failure> {
    let (mut cmd, source) = asset_request(url, part, resume);
    let out = cmd
        .output()
        .map_err(|e| Failure::Fatal(format!("Windows 下载工具无法启动：{e}")))?;
    if out.status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&out.stderr);
    let message = if detail.trim().is_empty() {
        format!("下载工具意外退出（{source}），请重新点击下载以续传")
    } else {
        format!("下载失败（{source}）：{}", detail.trim())
    };
    let status = String::from_utf8_lossy(&out.stdout);
    match out.status.code() {
        Some(33 | 36) if resume => Err(Failure::Restart(message)),
        Some(22) if resume && status == "416" => Err(Failure::Restart(message)),
        Some(22) if matches!(&*status, "408" | "429" | "500" | "502" | "503" | "504") => {
            Err(Failure::Interrupted(message))
        }
        Some(5 | 6 | 7 | 16 | 18 | 28 | 52 | 55 | 56 | 92) => Err(Failure::Interrupted(message)),
        _ => Err(Failure::Fatal(message)),
    }
}

// Only reuse partial bytes belonging to the requested SHA-256. Verification
// of the entire file is still required before promotion to kvm.exe.
pub fn download(
    dest: &Path,
    digest: &str,
    mut transfer: impl FnMut(&Path, bool) -> Result<(), Failure>,
    verify: impl Fn(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let part = dest.with_extension("exe.part");
    let marker = dest.with_extension("exe.part.sha256");
    let discard = || match fs::remove_file(&part) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("无法清理下载临时文件：{e}")),
    };
    if fs::read_to_string(&marker).ok().as_deref() != Some(digest) {
        discard()?;
        fs::write(&marker, digest).map_err(|e| format!("无法保存续传信息：{e}"))?;
    }
    let finish = || {
        crate::update_cache::replace_verified(&part, dest)?;
        let _ = fs::remove_file(&marker);
        Ok(())
    };
    let mut attempts = 3;
    loop {
        let size = part.metadata().map_or(0, |m| m.len());
        if size > MAX_BYTES {
            discard()?;
            return Err("更新包大小异常".into());
        }
        let resume = size > 0;
        if resume && verify(&part).is_ok() {
            return finish();
        }
        attempts -= 1;
        match transfer(&part, resume) {
            Ok(()) => match verify(&part) {
                Ok(()) => return finish(),
                Err(e) => {
                    discard()?;
                    if !resume || attempts == 0 {
                        return Err(e);
                    }
                }
            },
            Err(Failure::Restart(e)) => {
                discard()?;
                if attempts == 0 {
                    return Err(e);
                }
            }
            Err(Failure::Interrupted(_)) if attempts > 0 => {
                std::thread::sleep(Duration::from_secs(2));
            }
            Err(Failure::Interrupted(e) | Failure::Fatal(e)) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_proxy_selection_and_overrides() {
        let settings = |servers: &str, existing: &str| {
            let mut cmd = Command::new("curl.exe");
            apply_proxy(
                &mut cmd,
                servers,
                "<local>;localhost;*.example.org;10.*",
                |key| key == existing,
            );
            cmd.get_envs()
                .map(|(k, v)| {
                    (
                        k.to_str().unwrap().to_owned(),
                        v.unwrap().to_str().unwrap().to_owned(),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let shared = settings("127.0.0.1:7890", "");
        assert_eq!(shared["HTTPS_PROXY"], "127.0.0.1:7890");
        assert_eq!(shared["NO_PROXY"], "localhost,example.org");
        let split = settings("http=localhost:80;HTTPS=localhost:8888", "NO_PROXY");
        assert_eq!(split["HTTPS_PROXY"], "localhost:8888");
        assert!(!split.contains_key("NO_PROXY"));
        assert!(settings("http=localhost:80", "").is_empty());
        assert!(settings("", "").is_empty());
        for key in ["HTTPS_PROXY", "ALL_PROXY"] {
            assert!(settings("localhost:8888", key).is_empty());
        }
    }

    fn with_cache(test: impl FnOnce(&Path)) {
        let dir = std::env::temp_dir().join(format!(
            "kvm-resume-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("kvm.exe");
        fs::write(&dest, b"old").unwrap();
        test(&dest);
        fs::remove_dir_all(dir).unwrap();
    }

    fn verify(path: &Path) -> Result<(), String> {
        if fs::read(path).unwrap() == b"complete" {
            Ok(())
        } else {
            Err("invalid".into())
        }
    }

    #[test]
    fn verified_partial_is_promoted_without_another_request() {
        with_cache(|dest| {
            fs::write(dest.with_extension("exe.part"), b"complete").unwrap();
            fs::write(dest.with_extension("exe.part.sha256"), b"digest").unwrap();
            download(dest, "digest", |_, _| panic!("unexpected download"), verify).unwrap();
            assert_eq!(fs::read(dest).unwrap(), b"complete");
            assert!(!dest.with_extension("exe.part.sha256").exists());
        });
    }

    #[test]
    fn retry_then_resume_on_next_click() {
        with_cache(|dest| {
            let mut calls = 0;
            let result = download(
                dest,
                "digest",
                |part, resume| {
                    assert_eq!(resume, calls != 0);
                    calls += 1;
                    fs::write(part, b"com").unwrap();
                    Err(Failure::Interrupted("timeout".into()))
                },
                verify,
            );
            assert_eq!(result.unwrap_err(), "timeout");
            assert_eq!(calls, 3);
            assert_eq!(fs::read(dest).unwrap(), b"old");
            download(
                dest,
                "digest",
                |part, resume| {
                    assert!(resume);
                    assert_eq!(fs::read(part).unwrap(), b"com");
                    fs::write(part, b"complete").unwrap();
                    Ok(())
                },
                verify,
            )
            .unwrap();
            assert_eq!(fs::read(dest).unwrap(), b"complete");
            assert_eq!(fs::read_dir(dest.parent().unwrap()).unwrap().count(), 1);
        });
    }

    #[test]
    fn fresh_download_after_unsupported_range_or_corrupt_prefix() {
        for rejected in [true, false] {
            with_cache(|dest| {
                fs::write(dest.with_extension("exe.part"), b"broken").unwrap();
                fs::write(dest.with_extension("exe.part.sha256"), b"digest").unwrap();
                let mut calls = 0;
                download(
                    dest,
                    "digest",
                    |part, resume| {
                        calls += 1;
                        if resume {
                            assert_eq!(calls, 1);
                            if rejected {
                                return Err(Failure::Restart("416".into()));
                            }
                        } else {
                            assert!(!part.exists());
                            fs::write(part, b"complete").unwrap();
                        }
                        Ok(())
                    },
                    verify,
                )
                .unwrap();
                assert_eq!(calls, 2);
            });
        }
    }

    #[test]
    fn different_digest_discards_stale_bytes_and_invalid_download_never_replaces_cache() {
        with_cache(|dest| {
            fs::write(dest.with_extension("exe.part"), b"complete").unwrap();
            fs::write(dest.with_extension("exe.part.sha256"), b"previous").unwrap();
            let result = download(
                dest,
                "new",
                |part, resume| {
                    assert!(!resume && !part.exists());
                    fs::write(part, b"invalid").unwrap();
                    Ok(())
                },
                verify,
            );
            assert_eq!(result.unwrap_err(), "invalid");
            assert_eq!(fs::read(dest).unwrap(), b"old");
            assert!(!dest.with_extension("exe.part").exists());
        });
    }

    #[test]
    fn https_only_and_no_total_time_limit_for_assets() {
        let (cmd, _) = asset_request("https://example.org/", Path::new("file.part"), true);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert!(args.windows(2).any(|v| v == ["--proto", "=https"]));
        assert!(args.windows(2).any(|v| v == ["--proto-redir", "=https"]));
        assert!(!args.contains(&"--max-time"));
        assert!(args.windows(2).any(|v| v == ["--continue-at", "-"]));
        assert!(args.windows(2).any(|v| v == ["--speed-time", "60"]));
    }

    #[test]
    fn reject_plain_http_before_contacting_server() {
        with_cache(|dest| {
            let error = fetch(
                "http://127.0.0.1:1/",
                &dest.with_extension("exe.part"),
                false,
            )
            .unwrap_err();
            assert!(matches!(error, Failure::Fatal(message) if message.contains("curl: (1)")));
        });
    }
}

// Use GitHub's public release feed only as a negative check. Never derive
// installer URLs or checksums from XML. If uncertain, query the Releases API.
const FEED: &str = "https://github.com/HeavenKnows/kvm/releases.atom";
const TAG: &str = "https://github.com/HeavenKnows/kvm/releases/tag/v";

pub fn feed_is_current(current: &str) -> bool {
    let (mut cmd, _) = curl();
    cmd.args(["--max-time", "12", "--max-filesize", "2000000", FEED])
        .output()
        .is_ok_and(|out| out.status.success() && matches_latest(&out.stdout, current))
}

fn matches_latest(data: &[u8], current: &str) -> bool {
    use xml::reader::{EventReader, XmlEvent};
    const NS: &str = "http://www.w3.org/2005/Atom";
    let Ok(version) = semver::Version::parse(current) else {
        return false;
    };
    let mut seen = false;
    let mut entry = false;
    let mut linked = false;
    for event in EventReader::new(data) {
        match event {
            Ok(XmlEvent::StartElement {
                name, attributes, ..
            }) if name.namespace.as_deref() == Some(NS) => {
                if name.local_name == "entry" {
                    if entry {
                        return false;
                    }
                    entry = true;
                    linked = false;
                } else if entry && name.local_name == "link" {
                    let Some(tag) = attributes
                        .iter()
                        .find(|a| a.name.local_name == "href")
                        .and_then(|a| a.value.strip_prefix(TAG))
                    else {
                        continue;
                    };
                    let Ok(candidate) = semver::Version::parse(tag) else {
                        return false;
                    };
                    if candidate > version {
                        return false;
                    }
                    seen |= candidate == version;
                    linked = true;
                }
            }
            Ok(XmlEvent::EndElement { name })
                if name.namespace.as_deref() == Some(NS) && name.local_name == "entry" =>
            {
                if !linked {
                    return false;
                }
                entry = false;
            }
            Err(_) => return false,
            _ => {}
        }
    }
    seen && !entry
}

pub fn api_body<'a>(response: &'a [u8], source: &str) -> Result<&'a [u8], String> {
    let (body, code) = response.split_at(response.len().saturating_sub(3));
    if code == b"200" {
        return Ok(body);
    }
    let limited = code == b"429"
        || (code == b"403"
            && serde_json::from_slice::<serde_json::Value>(body)
                .ok()
                .and_then(|json| {
                    json["message"]
                        .as_str()
                        .map(|m| m.to_ascii_lowercase().contains("rate limit"))
                })
                == Some(true));
    if limited {
        return Err(format!(
            "GitHub API 请求次数已达上限（{source}），请稍后重试。"
        ));
    }
    Err(format!(
        "检查更新失败（{source}），GitHub 返回 HTTP {}",
        String::from_utf8_lossy(code)
    ))
}

#[cfg(test)]
mod release_tests {
    use super::*;

    #[test]
    fn exact_latest_only_and_malformed_feed_falls_back() {
        let feed = format!(
            r#"<feed xmlns="http://www.w3.org/2005/Atom"><entry><link href="{TAG}0.5.0-beta.34"/></entry><entry><link href="{TAG}0.5.0-beta.33"/></entry></feed>"#
        );
        let current = "0.5.0-beta.34";
        assert!(matches_latest(feed.as_bytes(), current));
        assert!(!matches_latest(feed.as_bytes(), "0.5.0-beta.33"));
        assert!(!matches_latest(
            feed.replace("beta.33", "beta.100").as_bytes(),
            current
        ));
        assert!(!matches_latest(
            feed.replace(TAG, "https://example.org/v").as_bytes(),
            current
        ));
        assert!(!matches_latest(&feed.as_bytes()[..feed.len() - 1], current));
        assert!(!matches_latest(b"<html>blocked</html>", current));
    }

    #[test]
    fn distinguish_rate_limit_from_other_denials() {
        assert_eq!(api_body(b"[]200", "").unwrap(), b"[]");
        let error = api_body(
            br#"{"message":"API rate limit exceeded for private address."}403"#,
            "proxy",
        )
        .unwrap_err();
        assert!(error.contains("上限") && !error.contains("private"));
        assert!(api_body(b"denied403", "").unwrap_err().contains("403"));
        assert!(api_body(b"429", "").unwrap_err().contains("上限"));
    }

    #[test]
    #[ignore = "optional network check using GitHub's public Atom feed"]
    fn public_feed_at_current_version() {
        assert!(feed_is_current(env!("CARGO_PKG_VERSION")));
    }
}
