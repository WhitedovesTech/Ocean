//! Wire literals required for compatibility with the existing unchanged web client.
//! Keeping them in one module lets future renames update a single place.

pub const DISCOVERY_PATH: &str = "/.well-known/ocean/environment";
pub const SESSION_COOKIE_PREFIX: &str = "ocean_session";
pub const LEGACY_PROTOCOL_HEADER: &str = "x-ocean-orchestration-protocol";
pub const DEFAULT_PROJECT_CONFIG_FILE: &str = "ocean.json";
pub const TOKEN_EXCHANGE_GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
pub const ACCESS_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";
pub const BOOTSTRAP_TOKEN_TYPE: &str = "urn:ocean:params:oauth:token-type:environment-bootstrap";
