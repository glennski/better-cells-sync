//! Sign-in and tokens, protocol section 4.

mod login;
mod tokens;

pub use login::{Login, LoginSession, begin_login};
pub use tokens::{KeyringStore, MemoryStore, Secret, TokenManager, TokenSet, TokenStore};

pub(crate) const CLIENT_ID: &str = "cells-sync";
pub(crate) const SCOPE: &str = "openid email profile pydio offline";
