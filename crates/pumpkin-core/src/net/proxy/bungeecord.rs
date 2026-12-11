use arc_swap::ArcSwap;
use std::sync::Arc;
use std::{net::IpAddr, net::SocketAddr};
use thiserror::Error;
use tracing::warn;

use crate::net::{GameProfile, management::auth::is_valid_secret, offline_uuid};
use pumpkin_protocol::Property;

/// The property name the `BungeeGuard` plugin uses to forward its shared
/// secret inside the profile properties.
const BUNGEEGUARD_TOKEN_PROPERTY: &str = "bungeeguard-token";

#[derive(Error, Debug)]
pub enum BungeeCordError {
    #[error("Failed to parse address")]
    FailedParseAddress,
    #[error("Failed to parse UUID")]
    FailedParseUUID,
    #[error("Failed to parse properties")]
    FailedParseProperties,
    #[error("No BungeeGuard token in forwarded data")]
    MissingToken,
    #[error("Invalid BungeeGuard token")]
    InvalidToken,
}

/// Attempts to login a player via `BungeeCord`.
///
/// This function should be called when receiving the `SLoginStart` packet.
/// It utilizes the `server_address` received in the `SHandShake` packet,
/// which may contain optional data about the client:
///
/// 1. IP address (if `ip_forward` is enabled on the `BungeeCord` server)
/// 2. UUID (if `ip_forward` is enabled on the `BungeeCord` server)
/// 3. Game profile properties (if `ip_forward` and `online_mode` are enabled on the `BungeeCord` server)
///
/// If a `secret` is configured, the properties must contain a property named
/// `bungeeguard-token` holding the secret, as injected by the `BungeeGuard`
/// plugin. The token property is stripped from the profile, and a missing or
/// mismatched token rejects the connection. This also blocks players
/// connecting directly to this server, bypassing the proxy.
///
/// If any of the optional data is missing, the function will attempt to
/// determine the player's information locally.
pub fn bungeecord_login(
    client_address: &SocketAddr,
    server_address: &str,
    name: String,
    secret: &str,
) -> Result<(IpAddr, GameProfile), BungeeCordError> {
    let mut parts = server_address.split('\0');

    // Skip the first part (the actual server address/host)
    let _host = parts.next();

    let ip = match parts.next() {
        Some(ip_str) if !ip_str.is_empty() => ip_str
            .parse()
            .map_err(|_| BungeeCordError::FailedParseAddress)?,
        _ => client_address.ip(),
    };

    let id = match parts.next() {
        Some(uuid_str) if !uuid_str.is_empty() => uuid_str
            .parse()
            .map_err(|_| BungeeCordError::FailedParseUUID)?,
        _ => offline_uuid(&name),
    };

    let mut properties: Vec<Property> = match parts.next() {
        Some(json_str) if !json_str.is_empty() => {
            serde_json::from_str(json_str).map_err(|_| BungeeCordError::FailedParseProperties)?
        }
        _ => Vec::new(),
    };

    // The `BungeeGuard` plugin injects the shared secret as a property named
    // `bungeeguard-token` inside the forwarded profile properties. When a
    // secret is configured, that property must be present and hold the
    // secret; the property is then stripped so it never reaches the game
    // profile. This also blocks players connecting directly instead of
    // through the proxy.
    if !secret.is_empty() {
        let token_props: Vec<&Property> = properties
            .iter()
            .filter(|property| property.name.as_ref() == BUNGEEGUARD_TOKEN_PROPERTY)
            .collect();

        match token_props.as_slice() {
            [token] if is_valid_secret(token.value.as_ref(), secret) => {
                properties.retain(|property| property.name.as_ref() != BUNGEEGUARD_TOKEN_PROPERTY);
            }
            [] => {
                warn!(
                    "Rejecting login: forwarded data has no `{}` property \
                     ({} parts, property names: {:?})",
                    BUNGEEGUARD_TOKEN_PROPERTY,
                    server_address.split('\0').count(),
                    properties
                        .iter()
                        .map(|p| p.name.as_ref())
                        .collect::<Vec<_>>()
                );
                return Err(BungeeCordError::MissingToken);
            }
            _ => {
                // Not even a hash of the secret: an unsalted one confirms a guess offline.
                warn!(
                    "Rejecting login: expected exactly one `{}` property, found {}",
                    BUNGEEGUARD_TOKEN_PROPERTY,
                    token_props.len()
                );
                return Err(BungeeCordError::InvalidToken);
            }
        }
    }

    Ok((
        ip,
        GameProfile {
            id,
            name,
            properties: ArcSwap::new(Arc::new(properties)),
            profile_actions: None,
        },
    ))
}
