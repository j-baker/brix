//! Keeping to the rate a server allows.
//!
//! Nix fetches inputs one after the other, so a server that answers 429
//! ("too many requests") slows down everything Nix asks of it. brix
//! fetches ahead on several threads (`brix/src/fetching.rs`), which would
//! each go on asking. So a 429 pauses its host for the whole process
//! ([`pause`]): nobody asks it anything until the pause is over
//! ([`wait`]), and a fetch made ahead of time ([`speculatively`]) gives up
//! instead of waiting, to be made again if evaluation needs it.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use brix_store::url::parse_url;

use crate::attrs::maybe_get_str_attr;
use crate::input::{Input, Scheme};

/// When each paused host may be asked again. Servers count requests by
/// address or token, not by session, so this is the process's.
static PAUSED: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);

thread_local! {
    /// Set while this thread fetches ahead of time: whether that fetch
    /// gave up.
    static SPECULATIVE: Cell<Option<bool>> = const { Cell::new(None) };
}

/// GitHub's hosts redirect to each other and share their limits.
fn canonical(host: &str) -> String {
    let host = host.to_ascii_lowercase();
    if host.ends_with(".github.com") {
        return "github.com".to_owned();
    }
    host
}

/// The name `url`'s server is throttled under.
pub fn url_host(url: &str) -> Option<String> {
    let authority = parse_url(url, true, &|_| {}).ok()?.authority?;
    let host = canonical(&authority.host);
    Some(match authority.port {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// The name of the server `input` is fetched from, if it has one.
pub fn input_host(input: &Input) -> Option<String> {
    match input.scheme? {
        scheme @ (Scheme::GitHub | Scheme::GitLab | Scheme::SourceHut) => {
            let host = maybe_get_str_attr(&input.attrs, "host").ok()?;
            Some(canonical(host.or(scheme.default_host())?))
        }
        _ => url_host(maybe_get_str_attr(&input.attrs, "url").ok()??),
    }
}

/// Whether `input` comes from a Git forge: by its scheme, or as a tarball
/// or repository of one of the public ones.
pub fn is_from_forge(input: &Input) -> bool {
    let forges = [Scheme::GitHub, Scheme::GitLab, Scheme::SourceHut];
    match input.scheme {
        Some(scheme) if forges.contains(&scheme) => true,
        _ => input_host(input)
            .is_some_and(|host| forges.iter().any(|f| f.default_host() == Some(&*host))),
    }
}

/// Asks `host` nothing for `delay`, or for longer if it is already paused
/// for longer.
pub fn pause(host: &str, delay: Duration) {
    // A delay past the end of time is no pause anyone could wait out.
    let Some(until) = Instant::now().checked_add(delay) else {
        return;
    };
    let mut paused = PAUSED.lock().expect("paused hosts poisoned");
    let current = paused
        .get_or_insert_default()
        .entry(host.to_owned())
        .or_insert(until);
    *current = until.max(*current);
}

/// How much longer `host` is paused, if it is.
pub fn paused_for(host: &str) -> Option<Duration> {
    let paused = PAUSED.lock().expect("paused hosts poisoned");
    let left = paused
        .as_ref()?
        .get(host)?
        .saturating_duration_since(Instant::now());
    (!left.is_zero()).then_some(left)
}

/// Runs `fetch` as one nobody is waiting for: it gives up where another
/// would wait for a paused host. Returns whether it did; its result then
/// means nothing.
pub fn speculatively<R>(fetch: impl FnOnce() -> R) -> (R, bool) {
    /// Ends the speculation when `speculatively` does, even by a panic.
    struct End;
    impl Drop for End {
        fn drop(&mut self) {
            SPECULATIVE.set(None);
        }
    }
    let _end = End;
    SPECULATIVE.set(Some(false));
    let result = fetch();
    (result, SPECULATIVE.get() == Some(true))
}

/// Runs `f`, part of a fetch that may be speculative, as if somebody were
/// waiting for it: for asking a binary cache, which is not asked again
/// once a request to it has failed.
pub(super) fn patiently<R>(f: impl FnOnce() -> R) -> R {
    /// Restores the speculation, even after a panic.
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SPECULATIVE.set(self.0);
        }
    }
    let _restore = Restore(SPECULATIVE.take());
    f()
}

/// Whether this thread's fetch is to give up rather than wait, which it
/// is then taken to have done.
pub(super) fn give_up() -> bool {
    let speculative = SPECULATIVE.get().is_some();
    if speculative {
        SPECULATIVE.set(Some(true));
    }
    speculative
}

/// Waits until `host` may be asked, saying so through `warn`. `false` if
/// the fetch is to give up instead.
#[must_use]
pub(super) fn wait(host: &str, warn: &dyn Fn(&str)) -> bool {
    // Another thread may have been refused meanwhile.
    while let Some(left) = paused_for(host) {
        if give_up() {
            return false;
        }
        warn(&format!(
            "'{host}' is limiting requests (HTTP error 429); asking it again in {} ms",
            left.as_millis()
        ));
        std::thread::sleep(left);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::FetchSettings;

    fn input(url: &str) -> Input {
        Input::from_url_str(&FetchSettings::default(), url, true).unwrap()
    }

    #[test]
    fn github_is_one_host() {
        for url in [
            "https://github.com/a/b/archive/c.tar.gz",
            "https://api.github.com/repos/a/b/commits/HEAD",
            "https://CODELOAD.github.com/a/b/tar.gz/c",
        ] {
            assert_eq!(url_host(url).as_deref(), Some("github.com"), "{url}");
        }
        assert_eq!(
            url_host("https://notgithub.com/x").as_deref(),
            Some("notgithub.com")
        );
        assert_eq!(
            url_host("http://127.0.0.1:81/x").as_deref(),
            Some("127.0.0.1:81")
        );
    }

    #[test]
    fn inputs_have_the_host_they_are_fetched_from() {
        for (url, host, forge) in [
            ("github:a/b", "github.com", true),
            ("github:a/b?host=ghe.example", "ghe.example", true),
            ("gitlab:a/b", "gitlab.com", true),
            (
                "https://github.com/a/b/archive/c.tar.gz",
                "github.com",
                true,
            ),
            ("git+https://github.com/a/b", "github.com", true),
            ("https://example.org/a.tar.gz", "example.org", false),
        ] {
            let input = input(url);
            assert_eq!(input_host(&input).as_deref(), Some(host), "{url}");
            assert_eq!(is_from_forge(&input), forge, "{url}");
        }
    }

    #[test]
    fn a_pause_is_waited_out_or_given_up_on() {
        let host = "throttle-test.example";
        assert_eq!(paused_for(host), None);
        pause(host, Duration::from_millis(80));
        // A shorter one does not cut it short.
        pause(host, Duration::ZERO);
        assert_eq!(speculatively(|| wait(host, &|_| {})), (false, true));
        let patient = || patiently(|| wait(host, &|_| {}));
        assert_eq!(speculatively(patient), (true, false));
        pause(host, Duration::from_millis(80));
        let started = Instant::now();
        assert!(wait(host, &|_| {}));
        assert!(started.elapsed() >= Duration::from_millis(20));
        assert_eq!(speculatively(|| wait(host, &|_| {})), (true, false));
    }
}
