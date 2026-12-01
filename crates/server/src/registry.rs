//! Which websites exist and which API keys are valid.
//!
//! Both come from two places: the config file, which is fixed for the life
//! of the process, and ClickHouse, where the admin API writes them. The
//! ClickHouse part is re-read every few seconds, so a website or a key added
//! through the API works without a restart, on every instance.

use crate::{clickhouse::Ch, config::{Config, Website}};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    /// Query API and server-side events.
    Reader,
    /// Also the admin API.
    Admin,
}

pub struct Registry {
    sites: RwLock<Arc<HashMap<Uuid, Website>>>,
    keys: RwLock<Arc<HashMap<String, Role>>>,
    config_sites: HashMap<Uuid, Website>,
    config_keys: HashMap<String, Role>,
}

/// Keys are compared and stored as their SHA-256, never in the clear.
pub fn key_hash(key: &str) -> String {
    Sha256::digest(key.trim().as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

impl Registry {
    pub fn new(cfg: &Config) -> Self {
        let config_sites = cfg.website_index();
        let mut config_keys: HashMap<String, Role> = cfg.api_keys.iter().map(|k| (key_hash(k), Role::Reader)).collect();
        for k in &cfg.admin_keys {
            config_keys.insert(key_hash(k), Role::Admin);
        }
        Self {
            sites: RwLock::new(Arc::new(config_sites.clone())),
            keys: RwLock::new(Arc::new(config_keys.clone())),
            config_sites,
            config_keys,
        }
    }

    pub fn sites(&self) -> Arc<HashMap<Uuid, Website>> {
        self.sites.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn has_site(&self, id: &Uuid) -> bool {
        self.sites().contains_key(id)
    }

    pub fn in_config(&self, id: &Uuid) -> bool {
        self.config_sites.contains_key(id)
    }

    /// The role of a key as presented in an `Authorization: Bearer` header.
    pub fn role(&self, presented: &str) -> Option<Role> {
        let keys = self.keys.read().map(|g| g.clone()).unwrap_or_default();
        keys.get(&key_hash(presented)).copied()
    }

    pub fn key_count(&self) -> usize {
        self.keys.read().map(|g| g.len()).unwrap_or(0)
    }

    /// Reads the websites and keys stored in ClickHouse and puts them next
    /// to the ones from the config file. The config wins on a clash.
    pub async fn refresh(&self, ch: &Ch) -> Result<(), String> {
        let sites_sql = format!("SELECT toString(id) AS id, name, domains FROM {}.websites FINAL WHERE deleted = 0", ch.db);
        let keys_sql = format!("SELECT key_hash, admin FROM {}.api_keys FINAL WHERE deleted = 0", ch.db);
        let (sites, keys) = tokio::join!(ch.query(&sites_sql, &[]), ch.query(&keys_sql, &[]));
        let (sites, keys) = (sites?, keys?);

        let mut all_sites = HashMap::new();
        for row in sites["data"].as_array().into_iter().flatten() {
            let Some(id) = row["id"].as_str().and_then(|s| s.parse::<Uuid>().ok()) else { continue };
            let domains = row["domains"].as_array().into_iter().flatten().filter_map(|d| d.as_str().map(str::to_string)).collect();
            all_sites.insert(id, Website { id, name: row["name"].as_str().unwrap_or("").to_string(), domains });
        }
        all_sites.extend(self.config_sites.clone());

        let mut all_keys = HashMap::new();
        for row in keys["data"].as_array().into_iter().flatten() {
            let Some(hash) = row["key_hash"].as_str() else { continue };
            let role = if row["admin"].as_u64() == Some(1) { Role::Admin } else { Role::Reader };
            all_keys.insert(hash.to_string(), role);
        }
        all_keys.extend(self.config_keys.clone());

        if let Ok(mut g) = self.sites.write() {
            *g = Arc::new(all_sites);
        }
        if let Ok(mut g) = self.keys.write() {
            *g = Arc::new(all_keys);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(toml: &str) -> Config {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn keys_from_the_config_have_their_role() {
        let r = Registry::new(&cfg(
            r#"
            secret = "0123456789abcdef"
            api_keys = ["reader-key"]
            admin_keys = ["admin-key"]
            [[websites]]
            id = "11111111-2222-4333-8444-555555555555"
            "#,
        ));
        assert_eq!(r.role("reader-key"), Some(Role::Reader));
        assert_eq!(r.role(" admin-key "), Some(Role::Admin));
        assert_eq!(r.role("nope"), None);
        assert!(r.has_site(&"11111111-2222-4333-8444-555555555555".parse().unwrap()));
        assert!(!r.has_site(&Uuid::nil()));
    }

    #[test]
    fn a_key_is_never_kept_in_the_clear() {
        let h = key_hash("ifk_secret");
        assert_eq!(h.len(), 64);
        assert!(!h.contains("secret"));
        assert_eq!(h, key_hash("ifk_secret"));
    }
}
