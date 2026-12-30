//! Facade: workspace credential encryption lives in the `zg-store` crate,
//! shared with zg-lite.

pub(crate) use zg_store::workspace::credentials::{
    decrypt_api_key, delete_credentials_key, encrypt_api_key,
};
