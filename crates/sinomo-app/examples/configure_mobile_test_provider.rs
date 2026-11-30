//! Configure a fresh app through its normal daemon API without displaying secrets.
//! Usage: configure_mobile_test_provider LOOPBACK_ADDRESS VAULT_REFERENCE MODEL
//! The reference identifies an approved DeepSeek item in the cluster vault.
//! Existing accounts are rejected; a failed mutation is not retried by this tool.

use sinomo_app::backend::config::{add_provider_account, load_provider_config};
use sinomo_runtime::api::RemoteConfigClient;
use std::{net::SocketAddr, time::Duration};

fn main() -> Result<(), String> {
    let args = std::env::args().collect::<Vec<_>>();
    if args.len() != 4 {
        return Err(
            "usage: configure_mobile_test_provider LOOPBACK_ADDRESS VAULT_REFERENCE MODEL".into(),
        );
    }
    let address = args[1]
        .parse::<SocketAddr>()
        .map_err(|_| "invalid address")?;
    if !address.ip().is_loopback() || address.port() == 0 {
        return Err("use the app's explicit local/ADB-forwarded control endpoint".into());
    }
    let reference = sinomo_runtime::api::vault::ItemRef::parse(&args[2])
        .ok_or("invalid vault reference")?
        .encode();
    let client = RemoteConfigClient::new(address.to_string(), Duration::from_secs(15));
    let before = load_provider_config(&client).ok_or("cannot read provider configuration")?;
    if !before.accounts.is_empty() {
        return Err("provider accounts already exist; refusing to replace them".into());
    }
    add_provider_account(&client, "deepseek", "default", &reference, &args[3], "")
        .map_err(|_| "provider configuration failed; outcome must be checked before retry")?;
    println!(
        "configured DeepSeek/default with model {} through daemon RPC",
        args[3]
    );
    Ok(())
}
