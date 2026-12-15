use std::{net::SocketAddr, path::PathBuf};

pub struct Config {
    pub origin: String,
    pub listen: SocketAddr,
    pub data: PathBuf,
    pub web: PathBuf,
    pub password: String,
    pub operator: String,
    pub agent_exe: Option<PathBuf>,
}

impl Config {
    pub fn from_env() -> Result<Config, String> {
        Config::from_vars(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
    }

    fn from_vars(get: impl Fn(&str) -> Option<String>) -> Result<Config, String> {
        let origin = get("FARSIGHT_ORIGIN").ok_or("FARSIGHT_ORIGIN is required")?;
        check_origin(&origin).map_err(|e| format!("FARSIGHT_ORIGIN {origin:?}: {e}"))?;
        let password = match (
            get("FARSIGHT_ADMIN_PASSWORD"),
            get("FARSIGHT_ADMIN_PASSWORD_FILE"),
        ) {
            (Some(p), None) => p,
            (None, Some(f)) => std::fs::read_to_string(&f)
                .map_err(|e| format!("FARSIGHT_ADMIN_PASSWORD_FILE {f}: {e}"))?
                .trim_end_matches(['\r', '\n'])
                .to_string(),
            (None, None) => {
                return Err("set FARSIGHT_ADMIN_PASSWORD or FARSIGHT_ADMIN_PASSWORD_FILE".into());
            }
            _ => {
                return Err(
                    "set only one of FARSIGHT_ADMIN_PASSWORD and FARSIGHT_ADMIN_PASSWORD_FILE"
                        .into(),
                );
            }
        };
        if password.chars().count() < 12 {
            return Err("the administrator password needs at least 12 characters".into());
        }
        let operator = get("FARSIGHT_OPERATOR").unwrap_or_else(|| "Administrator".into());
        if operator.len() > farsight_proto::MAX_FIELD {
            return Err("FARSIGHT_OPERATOR is too long".into());
        }
        let listen = get("FARSIGHT_LISTEN").unwrap_or_else(|| "127.0.0.1:8080".into());
        Ok(Config {
            origin,
            listen: listen
                .parse()
                .map_err(|e| format!("FARSIGHT_LISTEN {listen:?}: {e}"))?,
            data: get("FARSIGHT_DATA").unwrap_or_else(|| "data".into()).into(),
            web: get("FARSIGHT_WEB").unwrap_or_else(|| "web".into()).into(),
            password,
            operator,
            agent_exe: get("FARSIGHT_AGENT_EXE").map(Into::into),
        })
    }
}

/// Agents sign this string and browsers send it as `Origin`, so it must already be in the
/// browser's form: lowercase, no path, no default port.
fn check_origin(s: &str) -> Result<(), &'static str> {
    const FORM: &str =
        "must look like https://host[:port], in lowercase, with no path or default port";
    let (scheme, rest) = s.split_once("://").ok_or(FORM)?;
    if !matches!(scheme, "http" | "https")
        || rest.is_empty()
        || rest.contains(['/', '?', '#', '@'])
        || s != s.to_ascii_lowercase()
    {
        return Err(FORM);
    }
    let (host, port) = match rest.rfind(':') {
        Some(i) if !rest[i..].contains(']') => (&rest[..i], Some(&rest[i + 1..])),
        _ => (rest, None),
    };
    if host.is_empty() {
        return Err(FORM);
    }
    if let Some(port) = port {
        let port: u16 = port.parse().map_err(|_| FORM)?;
        if port == if scheme == "https" { 443 } else { 80 } {
            return Err(FORM);
        }
    }
    if scheme == "http" && !matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
        return Err("http is allowed only for localhost, 127.0.0.1 and [::1]");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        for ok in [
            "https://remote.example.com",
            "https://a.example:8443",
            "http://localhost:8080",
            "http://127.0.0.1",
            "http://[::1]:9",
        ] {
            assert!(check_origin(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://remote.example.com",
            "https://remote.example.com/",
            "https://Remote.example.com",
            "https://remote.example.com:443",
            "http://localhost:80",
            "https://x.example/p",
            "remote.example.com",
            "ftp://x.example",
            "https://",
            "https://a@b.example",
            "https://x.example:",
            "https://x.example:99999",
        ] {
            assert!(check_origin(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn password_rules() {
        let env = |pw: &'static str| {
            move |k: &str| match k {
                "FARSIGHT_ORIGIN" => Some("https://x.example".to_string()),
                "FARSIGHT_ADMIN_PASSWORD" => Some(pw.to_string()),
                _ => None,
            }
        };
        assert!(Config::from_vars(env("elevenchars")).is_err());
        assert!(Config::from_vars(env("twelve chars")).is_ok());
    }
}
