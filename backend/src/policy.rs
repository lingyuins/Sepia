use crate::Store;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::{net::IpAddr, str::FromStr};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClientPolicy {
    pub ip_whitelist: Vec<String>,
    pub model_quotas: std::collections::HashMap<String, ModelQuota>,
    pub allowed_groups: Vec<String>,
    pub excluded_providers: Vec<i64>,
    /// Referenced model-group ids; their members widen the key's model scope.
    #[serde(default)]
    pub model_groups: Vec<i64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelGroup {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub members: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}
/// Virtual built-in group: every enabled route slug plus its candidate models,
/// recomputed on each read so new routes and candidates are granted live.
/// Id -1 can never collide with a SQLite rowid; it is never stored.
pub const ALL_ROUTES_GROUP_ID: i64 = -1;
/// Built-in channel groups ship with the console (localized labels and
/// hints); they can never be renamed or deleted.
pub const BUILTIN_CHANNEL_GROUP_IDS: &[&str] = &["official", "free", "team"];
pub fn is_builtin_channel_group(id: &str) -> bool {
    BUILTIN_CHANNEL_GROUP_IDS.contains(&id)
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ModelQuota {
    pub rpm: i64,
    pub tpm: i64,
}
impl Store {
    pub async fn set_client_policy(
        &self,
        key_id: i64,
        policy: &ClientPolicy,
    ) -> Result<(), String> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        Self::set_client_policy_tx(&mut tx, key_id, policy).await?;
        tx.commit().await.map_err(|e| e.to_string())
    }

    pub(crate) async fn set_client_policy_tx(
        tx: &mut crate::database::DatabaseTransaction<'_>,
        key_id: i64,
        policy: &ClientPolicy,
    ) -> Result<(), String> {
        for network in &policy.ip_whitelist {
            if network.parse::<IpAddr>().is_err() && ipnet::IpNet::from_str(network).is_err() {
                return Err("invalid IP whitelist".into());
            }
        }
        for id in &policy.model_groups {
            if *id == ALL_ROUTES_GROUP_ID {
                continue;
            }
            let exists = sqlx::query("SELECT id FROM model_groups WHERE id = ?")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
            if exists.is_none() {
                return Err("model group not found".into());
            }
        }
        if policy
            .model_quotas
            .values()
            .any(|quota| quota.rpm < 0 || quota.tpm < 0)
        {
            return Err("model quotas must be non-negative (0 = unlimited)".into());
        }
        sqlx::query("INSERT INTO client_key_policies (client_key_id, ip_whitelist, model_quotas, allowed_groups, excluded_providers, model_groups) VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(client_key_id) DO UPDATE SET ip_whitelist = excluded.ip_whitelist, model_quotas = excluded.model_quotas, allowed_groups = excluded.allowed_groups, excluded_providers = excluded.excluded_providers, model_groups = excluded.model_groups").bind(key_id).bind(serde_json::to_string(&policy.ip_whitelist).map_err(|e| e.to_string())?).bind(serde_json::to_string(&policy.model_quotas).map_err(|e| e.to_string())?).bind(serde_json::to_string(&policy.allowed_groups).map_err(|e| e.to_string())?).bind(serde_json::to_string(&policy.excluded_providers).map_err(|e| e.to_string())?).bind(serde_json::to_string(&policy.model_groups).map_err(|e| e.to_string())?).execute(&mut *tx).await.map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn client_policy(&self, key_id: i64) -> Result<ClientPolicy, String> {
        let row = sqlx::query("SELECT ip_whitelist, model_quotas, allowed_groups, excluded_providers, model_groups FROM client_key_policies WHERE client_key_id = ?").bind(key_id).fetch_optional(&self.pool).await.map_err(|e| e.to_string())?;
        row.map(|row| {
            Ok(ClientPolicy {
                ip_whitelist: serde_json::from_str(row.get("ip_whitelist"))
                    .map_err(|e| e.to_string())?,
                model_quotas: serde_json::from_str(row.get("model_quotas"))
                    .map_err(|e| e.to_string())?,
                allowed_groups: serde_json::from_str(row.get("allowed_groups"))
                    .map_err(|e| e.to_string())?,
                excluded_providers: serde_json::from_str(row.get("excluded_providers"))
                    .map_err(|e| e.to_string())?,
                model_groups: serde_json::from_str(row.get("model_groups"))
                    .map_err(|e| e.to_string())?,
            })
        })
        .unwrap_or_else(|| Ok(ClientPolicy::default()))
    }
    pub fn ip_allowed(policy: &ClientPolicy, address: IpAddr) -> bool {
        policy.ip_whitelist.is_empty()
            || policy.ip_whitelist.iter().any(|network| {
                network.parse::<IpAddr>().ok() == Some(address)
                    || ipnet::IpNet::from_str(network)
                        .ok()
                        .is_some_and(|network| network.contains(&address))
            })
    }
    pub async fn provider_allowed(&self, key_id: i64, provider_id: i64) -> Result<bool, String> {
        let policy = self.client_policy(key_id).await?;
        if policy.excluded_providers.contains(&provider_id) {
            return Ok(false);
        }
        if policy.allowed_groups.is_empty() {
            return Ok(true);
        }
        let group: String = sqlx::query("SELECT group_id FROM providers WHERE id = ?")
            .bind(provider_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("provider not found")?
            .get("group_id");
        Ok(policy.allowed_groups.contains(&group))
    }
    pub async fn channel_groups(&self) -> Result<Vec<crate::store::ChannelGroup>, String> {
        sqlx::query("SELECT id, name, description FROM channel_groups ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|row| {
                Ok(crate::store::ChannelGroup {
                    id: row.get("id"),
                    name: row.get("name"),
                    description: row.get("description"),
                })
            })
            .collect()
    }
    pub async fn set_group(&self, id: &str, name: &str, description: &str) -> Result<(), String> {
        let id = id.trim();
        if id.is_empty() {
            return Err("channel group id required".into());
        }
        let name = name.trim();
        if name.is_empty() {
            return Err("channel group name required".into());
        }
        let description = description.trim();
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        Self::ensure_unique_channel_group_name_tx(&mut tx, id, name).await?;
        sqlx::query("INSERT INTO channel_groups (id, name, description) VALUES (?, ?, ?) ON CONFLICT(id) DO UPDATE SET name = excluded.name, description = excluded.description").bind(id).bind(name).bind(description).execute(&mut tx).await.map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }
    async fn ensure_unique_channel_group_name_tx(
        tx: &mut crate::database::DatabaseTransaction<'_>,
        id: &str,
        name: &str,
    ) -> Result<(), String> {
        let rows = sqlx::query("SELECT id, name FROM channel_groups")
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        let wanted = name.to_lowercase();
        if !is_builtin_channel_group(id) && matches!(wanted.as_str(), "official" | "free" | "team")
        {
            return Err("channel group name already exists".into());
        }
        for row in rows {
            let existing_id: String = row.get("id");
            if existing_id == id {
                continue;
            }
            let existing_name: String = row.get("name");
            if existing_name.to_lowercase() == wanted {
                return Err("channel group name already exists".into());
            }
        }
        Ok(())
    }
    /// Renames an existing custom channel group. The id never changes, so key
    /// policies that allow the group keep pointing at the same identity.
    pub async fn update_channel_group(
        &self,
        id: &str,
        name: &str,
        description: Option<&str>,
    ) -> Result<crate::store::ChannelGroup, String> {
        if is_builtin_channel_group(id) {
            return Err("built-in channel group cannot be edited".into());
        }
        let name = name.trim();
        if name.is_empty() {
            return Err("channel group name required".into());
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let existing = sqlx::query("SELECT description FROM channel_groups WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        let Some(existing) = existing else {
            return Err("channel group not found".into());
        };
        let stored_description: String = existing.get("description");
        let description = match description {
            Some(value) => value.trim().to_string(),
            None => stored_description,
        };
        Self::ensure_unique_channel_group_name_tx(&mut tx, id, name).await?;
        sqlx::query("UPDATE channel_groups SET name = ?, description = ? WHERE id = ?")
            .bind(name)
            .bind(&description)
            .bind(id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(crate::store::ChannelGroup {
            id: id.to_string(),
            name: name.to_string(),
            description,
        })
    }
    /// Deletes a custom channel group only when no provider and no client-key
    /// policy references it. Checking both in the transaction keeps grants
    /// from silently losing (or widening) their meaning.
    pub async fn delete_channel_group(&self, id: &str) -> Result<(), String> {
        if is_builtin_channel_group(id) {
            return Err("built-in channel group cannot be deleted".into());
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let exists: Option<String> =
            sqlx::query_scalar("SELECT id FROM channel_groups WHERE id = ?")
                .bind(id)
                .fetch_optional(&mut tx)
                .await
                .map_err(|e| e.to_string())?;
        if exists.is_none() {
            return Err("channel group not found".into());
        }
        let provider = sqlx::query("SELECT id FROM providers WHERE group_id = ? LIMIT 1")
            .bind(id)
            .fetch_optional(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        if provider.is_some() {
            return Err("channel group is referenced by a provider".into());
        }
        let policies = sqlx::query("SELECT allowed_groups FROM client_key_policies")
            .fetch_all(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        for row in policies {
            let allowed: Vec<String> =
                serde_json::from_str(row.get("allowed_groups")).map_err(|e| e.to_string())?;
            if allowed.iter().any(|group| group == id) {
                return Err("channel group is referenced by a client key policy".into());
            }
        }
        let result = sqlx::query("DELETE FROM channel_groups WHERE id = ?")
            .bind(id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("channel group not found".into());
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn set_provider_group(&self, provider_id: i64, group_id: &str) -> Result<(), String> {
        sqlx::query("UPDATE providers SET group_id = ? WHERE id = ?")
            .bind(group_id)
            .bind(provider_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Current members of the virtual all-routes group (slugs first, then
    /// candidate models, deduplicated).
    async fn all_routes_members(&self) -> Result<Vec<String>, String> {
        let mut members = Vec::new();
        for route in self.routes().await? {
            if !route.enabled {
                continue;
            }
            if !members.contains(&route.slug) {
                members.push(route.slug);
            }
            for (_, model) in route.candidates {
                if !members.contains(&model) {
                    members.push(model);
                }
            }
        }
        Ok(members)
    }
    pub async fn model_groups(&self) -> Result<Vec<ModelGroup>, String> {
        let members = self.all_routes_members().await?;
        let mut groups = vec![ModelGroup {
            id: ALL_ROUTES_GROUP_ID,
            name: String::new(),
            description: String::new(),
            members,
            created_at: String::new(),
            updated_at: String::new(),
        }];
        groups.extend(
            sqlx::query("SELECT id, name, description, members, created_at, updated_at FROM model_groups ORDER BY id")
                .fetch_all(&self.pool)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|row| {
                    Ok(ModelGroup {
                        id: row.get("id"),
                        name: row.get("name"),
                        description: row.get("description"),
                        members: serde_json::from_str(row.get("members")).map_err(|e| e.to_string())?,
                        created_at: row.get("created_at"),
                        updated_at: row.get("updated_at"),
                    })
                })
                .collect::<Result<Vec<_>, String>>()?,
        );
        Ok(groups)
    }
    fn validate_model_group(name: &str, members: &[String]) -> Result<(), String> {
        if name.trim().is_empty() {
            return Err("model group name required".into());
        }
        if members.iter().any(|member| member.trim().is_empty()) {
            return Err("model group members must be non-empty".into());
        }
        Ok(())
    }
    pub async fn create_model_group(
        &self,
        name: &str,
        description: &str,
        members: &[String],
    ) -> Result<ModelGroup, String> {
        Self::validate_model_group(name, members)?;
        let id = crate::database::insert_id(
            &self.pool,
            self.pool.kind(),
            sqlx::query("INSERT INTO model_groups (name, description, members) VALUES (?, ?, ?)")
                .bind(name.trim())
                .bind(description.trim())
                .bind(serde_json::to_string(members).map_err(|e| e.to_string())?),
        )
        .await
        .map_err(|e| e.to_string())?;
        self.model_groups()
            .await?
            .into_iter()
            .find(|group| group.id == id)
            .ok_or("model group not saved".into())
    }
    pub async fn update_model_group(
        &self,
        id: i64,
        name: &str,
        description: &str,
        members: &[String],
    ) -> Result<ModelGroup, String> {
        if id == ALL_ROUTES_GROUP_ID {
            return Err("built-in model group cannot be edited".into());
        }
        Self::validate_model_group(name, members)?;
        let result = sqlx::query("UPDATE model_groups SET name = ?, description = ?, members = ?, updated_at = datetime('now') WHERE id = ?")
            .bind(name.trim())
            .bind(description.trim())
            .bind(serde_json::to_string(members).map_err(|e| e.to_string())?)
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("model group not found".into());
        }
        self.model_groups()
            .await?
            .into_iter()
            .find(|group| group.id == id)
            .ok_or("model group not found".into())
    }
    /// Deleting a group still referenced by a client-key policy is rejected;
    /// references are stored by id so renames never orphan them.
    pub async fn delete_model_group(&self, id: i64) -> Result<(), String> {
        if id == ALL_ROUTES_GROUP_ID {
            return Err("built-in model group cannot be deleted".into());
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let rows = sqlx::query("SELECT client_key_id, model_groups FROM client_key_policies")
            .fetch_all(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        for row in rows {
            let referenced: Vec<i64> =
                serde_json::from_str(row.get("model_groups")).map_err(|e| e.to_string())?;
            if referenced.contains(&id) {
                return Err("model group is referenced by a client key".into());
            }
        }
        let result = sqlx::query("DELETE FROM model_groups WHERE id = ?")
            .bind(id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("model group not found".into());
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Members of every model group referenced by a key's policy, deduplicated
    /// in reference order. Unknown group ids contribute nothing.
    pub async fn model_group_members(&self, key_id: i64) -> Result<Vec<String>, String> {
        let policy = self.client_policy(key_id).await?;
        if policy.model_groups.is_empty() {
            return Ok(Vec::new());
        }
        let groups = self.model_groups().await?;
        let mut members: Vec<String> = Vec::new();
        for id in &policy.model_groups {
            if let Some(group) = groups.iter().find(|group| group.id == *id) {
                for member in &group.members {
                    if !members.contains(member) {
                        members.push(member.clone());
                    }
                }
            }
        }
        Ok(members)
    }
}
