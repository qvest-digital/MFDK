//! The witness of a 2 + W set, as a static binary: it opens its store,
//! starts its log, peer channels and contact exchange, and applies the
//! witness's rules until one ends it ([`mfdk_replica::witness`]).
//!
//! Its configuration comes from the environment:
//!
//! ```text
//! MFDK_CLUSTER_ID      the instance's cluster id
//! MFDK_STORE           the store directory, an in-memory emptyDir
//! MFDK_PEER_LISTEN     address of the log's listener
//! MFDK_CONTACT_LISTEN  address of the contact listener
//! MFDK_PEERS           <node id>=<contact address>, comma separated; an
//!                      engine's node id hashes the incarnation it draws
//!                      at its start, so the list is written once the
//!                      engines run; the keying is interim
//! MFDK_TLS_CERT        PEM certificate chain of this voter
//! MFDK_TLS_KEY         PEM private key
//! MFDK_TLS_CA          PEM certificate of the instance CA
//! ```
//!
//! Exit codes: 78 for a configuration, store or wire version it refuses,
//! 70 for `store_full` and `log_stranded`, 1 for anything else.

use std::process::ExitCode;
use std::sync::Arc;

use mfdk_replica::contact::Timing;
use mfdk_replica::witness::{Params, Peer, Witness};
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::{TlsAcceptor, TlsConnector};

const MS: u64 = 1_000_000;

/// The timing the contact core holds until the log gives the values in
/// force: the longest hold D and the least lead cap, with w and g above
/// what a set on one network needs. The witness is not ready before.
const START: Timing = Timing {
    w: 20 * MS,
    g: 10 * MS,
    d: 10 * MS,
    m: 0,
    cap: 50 * MS,
};

fn var(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| format!("{name} is not set"))
}

fn peers(list: &str) -> Result<Vec<Peer>, String> {
    list.split(',')
        .map(|p| {
            let (id, contact) = p.split_once('=').ok_or(format!("peer {p:?}"))?;
            let id = id.parse().map_err(|_| format!("peer id {id:?}"))?;
            let contact = contact.to_string();
            Ok(Peer { id, contact })
        })
        .collect()
}

/// TLS that presents this voter's certificate and accepts only peers
/// holding one of the instance CA.
fn tls() -> Result<(TlsAcceptor, TlsConnector), String> {
    // ring builds with a C compiler alone, musl's included; its provider
    // has no post-quantum key exchange.
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let (cert, key, ca) = (
        var("MFDK_TLS_CERT")?,
        var("MFDK_TLS_KEY")?,
        var("MFDK_TLS_CA")?,
    );
    mfdk_replica::net::tls(provider, &cert, &key, &ca)
}

fn params() -> Result<Params, String> {
    let bind = |name| {
        let addr = var(name)?;
        std::net::TcpListener::bind(&addr).map_err(|e| format!("{name} {addr}: {e}"))
    };
    let (acceptor, connector) = tls()?;
    Ok(Params {
        cluster: var("MFDK_CLUSTER_ID")?,
        store: var("MFDK_STORE")?.into(),
        peers: peers(&var("MFDK_PEERS")?)?,
        listener: bind("MFDK_PEER_LISTEN")?,
        contact: bind("MFDK_CONTACT_LISTEN")?,
        acceptor,
        connector,
        timing: START,
        draw: mfdk_replica::draw,
    })
}

fn main() -> ExitCode {
    let params = match params() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("mfdk-witness: {e}");
            return ExitCode::from(78);
        }
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let e = runtime.block_on(async {
        match Witness::start(params).await {
            Ok(mut w) => w.run().await,
            Err(e) => e,
        }
    });
    eprintln!("mfdk-witness: {e}");
    ExitCode::from(e.exit_code())
}
