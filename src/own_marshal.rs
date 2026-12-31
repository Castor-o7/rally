//! The way in to the Marshal that Rally starts for itself. It asks every caller for a token, so that another
//! account on this computer can't read the agents' messages or send them any.
//!
//! - **Only from Rally's own folder.** Marshal's programs look for a token in the environment, then in a pairing,
//!   then in the person's own `~/.config/marshal`. Someone with a Marshal of their own has another one there, so
//!   nothing here looks anywhere else.
//! - **Read by the process that needs it**, and set for that process alone: never on a command line, in a setting
//!   or in the environment tmux hands to every session.
//! - **No way back.** Without the token nothing goes on, and there's no Marshal that asks for none.

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::home::Home;

/// Names Rally's folder of Marshal's settings to every `rally` that should use this Marshal. It isn't secret.
pub const CONFIG_ENV: &str = "RALLY_MARSHAL_CONFIG";
/// The hidden command that becomes Marshal's shim, with the token.
pub const SHIM_COMMAND: &str = "marshal-shim";
/// Marshal makes it at its first start and keeps it.
const TOKEN_FILE: &str = "local-token";
const LIMIT: Duration = Duration::from_secs(5);
/// How the two reasons that Marshal runs and still can't be used begin.
const UNREADABLE: &str = "Rally can't read its Marshal token";
const REFUSED: &str = "Marshal refused Rally's token";

/// The short words for the dashboard, and what to do, when `why` is one of those two.
pub fn shown(why: &str) -> Option<[&'static str; 2]> {
    if why.starts_with(UNREADABLE) {
        Some([
            "Rally can't read its key for messages",
            "Type rally status in a terminal",
        ])
    } else if why.starts_with(REFUSED) {
        Some([
            "Rally's key for messages isn't accepted",
            "Type rally stop, then rally, in a terminal",
        ])
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnMarshal {
    /// What its programs take as `XDG_CONFIG_HOME`.
    config: PathBuf,
}

impl OwnMarshal {
    pub fn of(home: &Home) -> Self {
        Self {
            config: home.root().join("parts/marshal/config"),
        }
    }

    /// The one this process was started to use, if any.
    pub fn from_env() -> Option<Self> {
        let config = std::env::var_os(CONFIG_ENV).filter(|dir| !dir.is_empty())?;
        Some(Self {
            config: config.into(),
        })
    }

    pub fn config(&self) -> &Path {
        &self.config
    }

    /// Where `marshal/<name>` is, and nowhere else.
    pub fn file(&self, name: &str) -> PathBuf {
        self.config.join("marshal").join(name)
    }

    /// Whether Marshal has made its token yet, readable or not.
    pub fn has_token(&self) -> bool {
        self.file(TOKEN_FILE).symlink_metadata().is_ok()
    }

    /// The token, or why there's none, for a person.
    pub fn token(&self) -> Result<String, String> {
        let file = self.file(TOKEN_FILE);
        let cant = |why: String| {
            format!(
                "{UNREADABLE}, in {}: {why}. Let your account read that file again, or, for a \
                 new token: `rally stop`, remove the file, then `rally`",
                file.display()
            )
        };
        let text = std::fs::read_to_string(&file).map_err(|why| cant(why.to_string()))?;
        match text.lines().next().map(str::trim) {
            Some(token) if !token.is_empty() => Ok(token.to_owned()),
            _ => Err(cant("it's empty".to_owned())),
        }
    }

    /// Where it listens, as Marshal's own programs are told.
    pub fn address(&self) -> Result<String, String> {
        let file = self.file("daemon-address");
        std::fs::read_to_string(&file)
            .map(|text| text.trim().to_owned())
            .map_err(|why| format!("can't read {}: {why}", file.display()))
    }

    /// Its certificate's fingerprint.
    pub fn pin(&self) -> Result<String, String> {
        let file = self.file(marshal_tls::PIN_FILE);
        std::fs::read_to_string(&file)
            .ok()
            .and_then(|text| marshal_tls::valid_pin(&text))
            .ok_or_else(|| format!("there's no certificate fingerprint in {}", file.display()))
    }

    /// Whether the messages port at `at` takes our token.
    pub fn takes_messages(&self, at: &str) -> Result<(), String> {
        // The start of any connection to it. It ends here, before anything is asked.
        let hello = "GET /myko HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
                     Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: cmFsbHktaXMtYXNraW5nIQ==\r\n";
        self.takes(at, hello)
    }

    /// Whether the hooks port at `at` takes our token.
    pub fn takes_hooks(&self, at: &str) -> Result<(), String> {
        // Marshal has nothing there and says so, but only to a caller it knows.
        self.takes(
            at,
            "POST /rally HTTP/1.1\r\nContent-Length: 0\r\nConnection: close\r\n",
        )
    }

    fn takes(&self, at: &str, request: &str) -> Result<(), String> {
        let token = self.token()?;
        let pin = self.pin()?;
        let nothing =
            |why: String| format!("nothing answers at {at} as Rally's Marshal does ({why})");
        let address: SocketAddr = at.parse().map_err(|_| format!("{at} isn't an address"))?;
        marshal_tls::install_provider();
        let tcp =
            TcpStream::connect_timeout(&address, LIMIT).map_err(|why| nothing(why.to_string()))?;
        let mut to = marshal_tls::connect_https_pinned(tcp, &pin)
            .map_err(|why| nothing(marshal_tls::handshake_failure(at, &why)))?;
        let mut head = [0; 12];
        to.sock
            .set_read_timeout(Some(LIMIT))
            .and_then(|()| {
                write!(
                    to,
                    "{request}Host: {at}\r\nAuthorization: Bearer {token}\r\n\r\n"
                )
            })
            .and_then(|()| to.flush())
            .and_then(|()| to.read_exact(&mut head))
            .map_err(|why| nothing(why.to_string()))?;
        match std::str::from_utf8(&head)
            .ok()
            .and_then(|head| head.get(9..12))
        {
            Some("401" | "403") => Err(format!(
                "{REFUSED}. Type `rally stop`, then `rally`: Marshal and your agents start again with the token Rally has now"
            )),
            Some("101" | "404") => Ok(()),
            _ => Err(nothing("its answer makes no sense".to_owned())),
        }
    }

    /// Becomes Marshal's shim with `args`, on this Marshal. It returns only why it couldn't.
    pub fn become_shim(&self, shim: &Path, args: &[std::ffi::OsString]) -> String {
        let token = match self.token() {
            Ok(token) => token,
            Err(why) => return why,
        };
        let why = Command::new(shim)
            .args(args)
            // The shim reads this folder before the person's own.
            .env("XDG_CONFIG_HOME", &self.config)
            .env(marshal_tls::TOKEN_ENV, token)
            .env_remove(marshal_tls::PIN_ENV)
            .exec();
        format!("couldn't start {}: {why}", shim.display())
    }

    /// What Marshal's client library may read: this folder, and the token just read from it.
    pub fn with_sources<T>(
        &self,
        work: impl FnOnce(&marshal_tls::Sources<'_>) -> T,
    ) -> Result<T, String> {
        let token = self.token()?;
        let env = |name: &str| (name == marshal_tls::TOKEN_ENV).then(|| token.clone());
        let files = |name: &str| vec![self.file(name)];
        Ok(work(&marshal_tls::Sources {
            env: &env,
            files: &files,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_that_cant_be_read_is_said_and_nothing_else_is_tried() {
        let dir = tempfile::tempdir().unwrap();
        let own = OwnMarshal::of(&Home::at(dir.path()));
        std::fs::create_dir_all(own.file("")).unwrap();
        let said = |own: &OwnMarshal| {
            let why = own.token().unwrap_err();
            assert!(
                why.starts_with("Rally can't read its Marshal token, in "),
                "{why}"
            );
            assert!(own.takes_hooks("127.0.0.1:9").unwrap_err() == why);
            assert!(own.with_sources(|_| ()).unwrap_err() == why);
            // It would run, and doesn't.
            assert_eq!(own.become_shim(Path::new("/bin/true"), &[]), why);
        };
        assert!(!own.has_token());
        said(&own);
        std::fs::write(own.file(TOKEN_FILE), "\n").unwrap();
        assert!(own.has_token());
        said(&own);
        std::fs::write(own.file(TOKEN_FILE), "made-up\n").unwrap();
        assert_eq!(own.token().unwrap(), "made-up");
        // A pairing beside it would come first, if Marshal's library were left to look by itself.
        let found = own.with_sources(marshal_tls::bearer).unwrap();
        assert_eq!(found.as_deref(), Some("made-up"));
    }
}
