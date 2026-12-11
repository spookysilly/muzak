import Foundation

/// The single desktop Safari identity Muzak presents to YouTube with the
/// user's account cookies. Must match `WEB_SAFARI_USER_AGENT` in
/// `crates/muzak-core/src/innertube.rs` (a muzak-core test checks this file).
enum WebIdentity {
    static let safariUserAgent =
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/27.2 Safari/605.1.15"
}
