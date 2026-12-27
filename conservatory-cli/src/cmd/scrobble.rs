//! The `scrobble` verbs.

use anyhow::{Context, Result};
use conservatory_core::db::{ReadPool, spawn_worker};

use crate::args::{ScrobbleAction, ScrobbleTokenAction};

/// The `scrobble` verb (Phase 9a): the headless surface for the outbox +
/// ListenBrainz client. Token storage is libsecret (async), so the whole verb
/// runs on the async runtime.
pub(crate) async fn run_scrobble(action: ScrobbleAction) -> Result<()> {
    use conservatory_core::scrobble::{
        LastfmClient, ListenBrainzClient, ScrobbleService, drain_ready,
    };

    // The configured service, resolved forgivingly (unknown -> ListenBrainz).
    let config = conservatory_core::config::load_default().context("loading config")?;
    let configured = ScrobbleService::parse(&config.scrobble.service);

    // Build the Last.fm client from the config app credentials + a session key;
    // errors with a helpful hint if either app credential is missing (they are
    // config-backed by design, not baked into the binary).
    let lastfm_client = |session_key: String| -> Result<LastfmClient> {
        let key = config.scrobble.lastfm_api_key.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "no lastfm_api_key in [scrobble]; add your Last.fm API key to config.toml"
            )
        })?;
        let secret = config.scrobble.lastfm_api_secret.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "no lastfm_api_secret in [scrobble]; add your Last.fm shared secret to config.toml"
            )
        })?;
        Ok(LastfmClient::new(key, secret, session_key))
    };

    // Resolve a service string override into a ScrobbleService, else the config's.
    let resolve_service =
        |override_str: &Option<String>| override_str.as_deref().map(ScrobbleService::parse);

    match action {
        ScrobbleAction::Status { db } => {
            let pool = ReadPool::new(db, 3).context("opening read pool")?;
            let pending = {
                let conn = pool.open().context("opening pool connection")?;
                conservatory_core::db::count_pending_scrobbles(&conn).context("counting outbox")?
            };
            println!("enabled\t{}", config.scrobble.enabled);
            println!("service\t{}", configured.as_str());
            println!("pending\t{pending}");
        }
        ScrobbleAction::Token { action } => {
            let store = conservatory_core::CredentialStore::secret_service()
                .await
                .context("connecting to the secret service")?;
            match action {
                ScrobbleTokenAction::Set { token, service } => {
                    let svc = resolve_service(&service).unwrap_or(configured);
                    store
                        .set(svc.token_ref(), &token)
                        .await
                        .context("storing token")?;
                    println!("stored {} token", svc.as_str());
                }
                ScrobbleTokenAction::Clear { service } => {
                    let svc = resolve_service(&service).unwrap_or(configured);
                    store
                        .delete(svc.token_ref())
                        .await
                        .context("clearing token")?;
                    println!("cleared {} token", svc.as_str());
                }
            }
        }
        ScrobbleAction::Flush { db } => {
            let token = scrobble_token(configured).await?;
            let worker = spawn_worker(db.clone()).context("spawning worker")?;
            let pool = ReadPool::new(db, 3).context("opening read pool")?;
            let now = chrono::Utc::now().timestamp();
            // Each service has its own client type; both implement ListenSubmitter,
            // so the drain is identical past construction.
            let report = match configured {
                ScrobbleService::ListenBrainz => {
                    let client = ListenBrainzClient::new(token);
                    drain_ready(&worker, &pool, configured, &client, now, 50).await
                }
                ScrobbleService::Lastfm => {
                    let client = lastfm_client(token)?;
                    drain_ready(&worker, &pool, configured, &client, now, 50).await
                }
            }
            .context("draining outbox")?;
            worker.shutdown_ack().await.context("shutdown ack")?;
            println!(
                "submitted\t{}\nretried\t{}\nparked\t{}",
                report.submitted, report.retried, report.parked
            );
        }
        ScrobbleAction::Test => match configured {
            ScrobbleService::ListenBrainz => {
                let token = scrobble_token(configured).await?;
                let client = ListenBrainzClient::new(token);
                match client.validate_token().await {
                    Ok(Some(user)) => println!("valid\t{user}"),
                    Ok(None) => println!("invalid"),
                    Err(e) => anyhow::bail!("validation request failed: {e}"),
                }
            }
            // Last.fm has no cheap "validate session" endpoint (a scrobble is the
            // real proof), so `test` reports whether the app credentials and a
            // stored session are both present.
            ScrobbleService::Lastfm => {
                let store = conservatory_core::CredentialStore::secret_service()
                    .await
                    .context("connecting to the secret service")?;
                let session = store
                    .get(configured.token_ref())
                    .await
                    .context("reading session key")?;
                let has_creds = config.scrobble.lastfm_api_key.is_some()
                    && config.scrobble.lastfm_api_secret.is_some();
                if !has_creds {
                    println!("not ready\tmissing lastfm_api_key/lastfm_api_secret in [scrobble]");
                } else if session.is_none() {
                    println!("not ready\tno session key; run `scrobble connect`");
                } else {
                    println!("ready\tapp credentials and session key present");
                }
            }
        },
        ScrobbleAction::Connect { token } => {
            if configured != ScrobbleService::Lastfm {
                anyhow::bail!(
                    "connect is the Last.fm web-auth flow; set [scrobble] service = \"lastfm\" first"
                );
            }
            let client = lastfm_client(String::new())?;
            match token {
                // Step 1: fetch a request token and print the approval URL.
                None => {
                    let req = client
                        .get_token()
                        .await
                        .map_err(|e| anyhow::anyhow!("getToken failed: {e}"))?;
                    println!("Open this URL in your browser and approve access:");
                    println!("  {}", client.auth_url(&req));
                    println!();
                    println!("Then finish with:  scrobble connect --token {req}");
                }
                // Step 2: exchange the approved token for a session key.
                Some(req) => {
                    let (session_key, name) = client
                        .get_session(&req)
                        .await
                        .map_err(|e| anyhow::anyhow!("getSession failed: {e}"))?;
                    let store = conservatory_core::CredentialStore::secret_service()
                        .await
                        .context("connecting to the secret service")?;
                    store
                        .set(ScrobbleService::Lastfm.token_ref(), &session_key)
                        .await
                        .context("storing session key")?;
                    println!("connected\t{name}");
                }
            }
        }
    }
    Ok(())
}

/// Fetch the stored token for `service`, erroring with a helpful hint if absent.
async fn scrobble_token(service: conservatory_core::ScrobbleService) -> Result<String> {
    let store = conservatory_core::CredentialStore::secret_service()
        .await
        .context("connecting to the secret service")?;
    store
        .get(service.token_ref())
        .await
        .context("reading token")?
        .ok_or_else(|| match service {
            conservatory_core::ScrobbleService::Lastfm => {
                anyhow::anyhow!("no Last.fm session stored; run `scrobble connect`")
            }
            _ => anyhow::anyhow!(
                "no {} token stored; run `scrobble token set <token>`",
                service.as_str()
            ),
        })
}
