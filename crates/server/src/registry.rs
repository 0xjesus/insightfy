//! Which websites exist and which API keys are valid.
//!
//! Both come from two places: the config file, which is fixed for the life
//! of the process, and ClickHouse, where the admin API writes them. The
//! ClickHouse part is re-read every few seconds, so a website or a key added
//! through the API works without a restart, on every instance.

use crate::{clickhouse::Ch, config::{Config, Website}};
use serde_json::{json, Value};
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

        self.put(all_sites, all_keys);
        Ok(())
    }

    fn put(&self, sites: HashMap<Uuid, Website>, keys: HashMap<String, Role>) {
        if let Ok(mut g) = self.sites.write() {
            *g = Arc::new(sites);
        }
        if let Ok(mut g) = self.keys.write() {
            *g = Arc::new(keys);
        }
    }

    /// The websites and keys that came from ClickHouse, as text to keep on
    /// disk: with it a process that starts before ClickHouse does (a
    /// reboot) knows them at once, instead of refusing their events until
    /// ClickHouse answers. Keys are in it as their hashes; what the config
    /// file defines is not in it at all.
    pub fn snapshot(&self) -> String {
        let mut sites: Vec<Value> = self
            .sites()
            .values()
            .filter(|s| !self.config_sites.contains_key(&s.id))
            .map(|s| json!({"id": s.id, "name": s.name, "domains": s.domains}))
            .collect();
        sites.sort_by_key(|s| s["id"].to_string());
        let keys = self.keys.read().map(|g| g.clone()).unwrap_or_default();
        let mut keys: Vec<Value> =
            keys.iter().filter(|(hash, _)| !self.config_keys.contains_key(*hash)).map(|(hash, role)| json!({"hash": hash, "admin": *role == Role::Admin})).collect();
        keys.sort_by_key(|k| k["hash"].to_string());
        json!({"websites": sites, "keys": keys}).to_string()
    }

    /// Loads what `snapshot` wrote. Returns how many websites and keys.
    pub fn restore(&self, snapshot: &str) -> Option<(usize, usize)> {
        let saved: Value = serde_json::from_str(snapshot).ok()?;
        let mut sites = HashMap::new();
        for row in saved["websites"].as_array()? {
            let Some(id) = row["id"].as_str().and_then(|s| s.parse::<Uuid>().ok()) else { continue };
            let domains = row["domains"].as_array().into_iter().flatten().filter_map(|d| d.as_str().map(str::to_string)).collect();
            sites.insert(id, Website { id, name: row["name"].as_str().unwrap_or("").to_string(), domains });
        }
        let mut keys = HashMap::new();
        for row in saved["keys"].as_array()? {
            let Some(hash) = row["hash"].as_str().filter(|h| h.len() == 64) else { continue };
            keys.insert(hash.to_string(), if row["admin"] == true { Role::Admin } else { Role::Reader });
        }
        let restored = (sites.len(), keys.len());
        sites.extend(self.config_sites.clone());
        keys.extend(self.config_keys.clone());
        self.put(sites, keys);
        Some(restored)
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
    fn what_came_from_clickhouse_is_kept_and_restored_without_what_the_config_defines() {
        let config = r#"
            secret = "0123456789abcdef"
            api_keys = ["reader-key"]
            [[websites]]
            id = "11111111-2222-4333-8444-555555555555"
            name = "From the file"
            "#;
        let r = Registry::new(&cfg(config));
        let api_site: Uuid = "99999999-2222-4333-8444-555555555555".parse().unwrap();
        let mut sites = r.config_sites.clone();
        sites.insert(api_site, Website { id: api_site, name: "From the API".into(), domains: vec!["blog.example.com".into()] });
        let mut keys = r.config_keys.clone();
        keys.insert(key_hash("ifk_reader"), Role::Reader);
        keys.insert(key_hash("ifk_admin"), Role::Admin);
        r.put(sites, keys);

        let saved = r.snapshot();
        assert!(!saved.contains("From the file") && !saved.contains(&key_hash("reader-key")), "the config's own are not saved: {saved}");
        assert!(!saved.contains("ifk_"), "no key in the clear: {saved}");
        assert_eq!(saved, r.snapshot(), "the same state is the same text");

        // Another process, started before ClickHouse.
        let fresh = Registry::new(&cfg(config));
        assert!(!fresh.has_site(&api_site));
        assert_eq!(fresh.restore(&saved), Some((1, 2)));
        assert_eq!(fresh.sites().get(&api_site).map(|s| s.domains.clone()), Some(vec!["blog.example.com".to_string()]));
        assert_eq!((fresh.role("ifk_reader"), fresh.role("ifk_admin"), fresh.role("reader-key")), (Some(Role::Reader), Some(Role::Admin), Some(Role::Reader)));
        assert!(fresh.has_site(&"11111111-2222-4333-8444-555555555555".parse().unwrap()));
        assert_eq!(fresh.snapshot(), saved);
        // A damaged file restores nothing and changes nothing.
        assert_eq!(fresh.restore("{\"websites\": [{\"id\""), None);
        assert_eq!(fresh.restore("[]"), None);
        assert!(fresh.has_site(&api_site));
    }

    #[test]
    fn a_key_is_never_kept_in_the_clear() {
        let h = key_hash("ifk_secret");
        assert_eq!(h.len(), 64);
        assert!(!h.contains("secret"));
        assert_eq!(h, key_hash("ifk_secret"));
    }
}
