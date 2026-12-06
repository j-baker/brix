//! `brix flakehub {login,logout,status}`: a brix extension, not a `nix`
//! command. See [`crate::flakehub`] for where the token is kept and how
//! fetches use it.

use std::io::{BufRead as _, IsTerminal as _, Write as _};

use brix_flake::native::http::HttpClient;
use brix_flake::native::netrc::Netrc;
use brix_flake::FetchSettings;
use rustix::termios::{self, LocalModes, OptionalActions};

use crate::commands::realise::fs_path;
use crate::commands::{print_stdout, Ctx};
use crate::flakehub::{self, Addresses, Status, Token};
use crate::{CliError, Result};

/// `brix flakehub login`: takes a token (from `--token-file`, or typed in
/// answer to a prompt), has FlakeHub confirm it, and stores it.
pub fn login(ctx: &Ctx<'_>) -> Result<()> {
    let addresses = Addresses::from_environment()?;
    let path = flakehub::token_file()?;
    let token = match ctx.inv.flag_value("token-file") {
        Some(file) => {
            let file = ctx.abs_path(file);
            let text = std::fs::read_to_string(fs_path(&file))
                .map_err(|e| brix::Error::io(format!("reading the token file '{file}'"), e))?;
            Token::parse(&text)
                .map_err(|why| CliError::msg(format!("'{file}' does not hold a token: {why}")))?
        }
        None => ask_for_token(&addresses)?,
    };
    // Nothing is stored unless FlakeHub accepts the token.
    let status = Fetch::new(ctx)?.status(&addresses, &token)?;
    flakehub::store_token(&path, &token)?;
    brix::log::stderr(&format!(
        "stored the FlakeHub token in '{}'",
        path.display()
    ));
    if ctx.inv.has("skip-status") {
        return Ok(());
    }
    print_stdout(&render(&status))
}

/// `brix flakehub logout`: forgets the stored token. The token itself
/// stays valid until it expires or is revoked on FlakeHub.
pub fn logout(_ctx: &Ctx<'_>) -> Result<()> {
    let path = flakehub::token_file()?;
    let message = if flakehub::remove_token(&path)? {
        format!("removed the FlakeHub token '{}'", path.display())
    } else {
        format!(
            "not logged in to FlakeHub: there is no token at '{}'",
            path.display()
        )
    };
    brix::log::stderr(&message);
    Ok(())
}

/// `brix flakehub status`: whether a token is stored and what FlakeHub
/// says of it.
pub fn status(ctx: &Ctx<'_>) -> Result<()> {
    let addresses = Addresses::from_environment()?;
    let path = flakehub::token_file()?;
    let Some(token) = flakehub::load_token(&path)? else {
        if ctx.inv.has("json") {
            return ctx.print_json(&serde_json::json!({ "loggedIn": false }));
        }
        let mut text = "Logged in: false\nTo log in, run `brix flakehub login`.\n".to_owned();
        // What `determinate-nixd` or `fh login` set up works without a
        // token of brix's own.
        let netrc_file = ctx.nix_conf()?.netrc_file();
        if let Some(netrc) = Netrc::load(&netrc_file) {
            for host in addresses.hosts() {
                if netrc.machine(&host).is_some() {
                    text.push_str(&format!(
                        "Fetches from {host} use the credentials in '{}'.\n",
                        netrc_file.display()
                    ));
                }
            }
        }
        return print_stdout(&text);
    };
    if flakehub::readable_by_others(&path) {
        brix::log::stderr(&format!(
            "warning: the FlakeHub token '{}' can be read by other users",
            path.display()
        ));
    }
    // A token that says it has expired needs no request to be known dead.
    if let Some(expiry) = token.expired_at(flakehub::now()) {
        return Err(CliError::msg(format!(
            "the FlakeHub token in '{}' expired at {}; run 'brix flakehub login' for a new one",
            path.display(),
            flakehub::format_time(expiry)
        )));
    }
    let status = Fetch::new(ctx)?.status(&addresses, &token)?;
    if ctx.inv.has("json") {
        return ctx.print_json(&serde_json::json!({
            "loggedIn": true,
            "gitHubUserName": status.gh_name,
            "tokenExpiresAt": status.expires_at,
            "tokenFile": path.to_string_lossy(),
        }));
    }
    print_stdout(&format!(
        "{}Token file: {}\n",
        render(&status),
        path.display()
    ))
}

/// A token's status as `fh status` words it.
fn render(status: &Status) -> String {
    format!(
        "Logged in: true\nGitHub user name: {}\nToken expires at: {}\n",
        status.gh_name,
        flakehub::format_time(status.expires_at)
    )
}

/// What the requests to FlakeHub's API are made with: the certificates
/// and timeouts every fetch of this command line uses.
struct Fetch {
    client: HttpClient,
    settings: FetchSettings,
}

impl Fetch {
    fn new(ctx: &Ctx<'_>) -> Result<Fetch> {
        let fetch = ctx.config()?.fetch;
        Ok(Fetch {
            client: HttpClient::with_ca_file(fetch.ssl_cert_file.as_deref()),
            settings: FetchSettings {
                download_attempts: fetch.download_attempts,
                download_retry_delay_ms: fetch.download_retry_delay_ms,
                connect_timeout: fetch.connect_timeout,
                ..FetchSettings::default()
            },
        })
    }

    fn status(&self, addresses: &Addresses, token: &Token) -> Result<Status> {
        flakehub::status(&self.client, addresses, token, &self.settings)
    }
}

/// Reads a token from standard input: on a terminal after saying where
/// to make one, and without showing what is typed; from a pipe as it
/// comes.
fn ask_for_token(addresses: &Addresses) -> Result<Token> {
    let stdin = std::io::stdin();
    let interactive = stdin.is_terminal();
    if interactive {
        let hostname = rustix::system::uname()
            .nodename()
            .to_string_lossy()
            .into_owned();
        let mut stderr = std::io::stderr().lock();
        let _ = write!(
            stderr,
            "Create a FlakeHub token at {}\nand paste it here (it is not shown): ",
            addresses.token_page(&hostname)
        );
        let _ = stderr.flush();
    }
    let line = {
        let _hidden = interactive.then(|| HiddenInput::new(&stdin));
        let mut line = String::new();
        let read = stdin.lock().read_line(&mut line);
        if interactive {
            // The newline the user typed was not echoed either.
            eprintln!();
        }
        read.map_err(|e| brix::Error::io("reading the token from standard input", e))?;
        line
    };
    Token::parse(&line).map_err(|why| {
        CliError::msg(format!(
            "no FlakeHub token was given ({why}); paste one, pipe one in, or name a file with '--token-file'"
        ))
    })
}

/// Turns the terminal's echo off for as long as it lives.
struct HiddenInput<'a> {
    stdin: &'a std::io::Stdin,
    /// The settings to put back; `None` if they could not be changed, in
    /// which case the input is shown.
    restore: Option<termios::Termios>,
}

impl<'a> HiddenInput<'a> {
    fn new(stdin: &'a std::io::Stdin) -> HiddenInput<'a> {
        let restore = termios::tcgetattr(stdin).ok().and_then(|original| {
            let mut hidden = original.clone();
            hidden.local_modes.remove(LocalModes::ECHO);
            termios::tcsetattr(stdin, OptionalActions::Now, &hidden)
                .ok()
                .map(|()| original)
        });
        HiddenInput { stdin, restore }
    }
}

impl Drop for HiddenInput<'_> {
    fn drop(&mut self) {
        if let Some(original) = &self.restore {
            let _ = termios::tcsetattr(self.stdin, OptionalActions::Now, original);
        }
    }
}
