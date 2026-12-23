//! The localhost origins: the pages this server serves. CORS allows them
//! ([`crate::checks::with_checks`]), and they may make changes ([`crate::pools::http_config`],
//! whose `HttpConfig` runkon-http's checks in front of every route are built from).

use axum::http::HeaderValue;

/// The origins a browser page served by this server on `port` sends: CORS allows these, and the
/// cross-origin check lets writes from them through.
pub fn localhost_origins(port: u16) -> Vec<HeaderValue> {
    vec![
        format!("http://localhost:{port}")
            .parse()
            .expect("localhost CORS origin is always valid for a u16 port"),
        format!("http://127.0.0.1:{port}")
            .parse()
            .expect("localhost CORS origin is always valid for a u16 port"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn localhost_origins_are_both_hosts_on_the_port() {
        assert_eq!(
            localhost_origins(3000),
            vec![
                HeaderValue::from_static("http://localhost:3000"),
                HeaderValue::from_static("http://127.0.0.1:3000"),
            ]
        );
    }
}
