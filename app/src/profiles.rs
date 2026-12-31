use std::str::FromStr;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct ProfileId(String);

impl ProfileId {
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    pub fn parse(value: impl Into<String>) -> Result<Self, ProfileError> {
        let value = value.into();
        uuid::Uuid::parse_str(&value).map_err(|_| ProfileError::InvalidProfileId)?;
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for ProfileId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProfileRole {
    Owner,
    Standard,
}

impl ProfileRole {
    fn as_db(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Standard => "standard",
        }
    }
}

impl FromStr for ProfileRole {
    type Err = ProfileError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "owner" => Ok(Self::Owner),
            // Legacy "kids" rows are normalized to Standard at startup; treat
            // any late legacy read the same way instead of exposing a PIN-era
            // restricted role.
            "standard" | "kids" => Ok(Self::Standard),
            _ => Err(ProfileError::InvalidRole),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalProfile {
    pub id: ProfileId,
    pub name: String,
    pub avatar: Option<String>,
    pub role: ProfileRole,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ProfileError {
    #[error("profile identifier is invalid")]
    InvalidProfileId,
    #[error("profile role is invalid")]
    InvalidRole,
    #[error("profile name must contain between 1 and 48 characters")]
    InvalidName,
    #[error("at least one Owner profile must remain")]
    LastOwner,
    #[error("profile was not found")]
    NotFound,
    #[error("the active profile cannot be deleted; switch profiles first")]
    ActiveProfile,
    #[error("profile database operation failed: {0}")]
    Database(String),
}

impl From<turso::Error> for ProfileError {
    fn from(error: turso::Error) -> Self {
        Self::Database(error.to_string())
    }
}

pub async fn list_profiles() -> Result<Vec<LocalProfile>, ProfileError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|error| ProfileError::Database(error.to_string()))?;
    let mut rows = conn
        .query(
            "SELECT id, name, avatar, role, created_at, updated_at
             FROM local_profiles ORDER BY created_at, id",
            (),
        )
        .await?;
    let mut profiles = Vec::new();
    while let Some(row) = rows.next().await? {
        profiles.push(LocalProfile {
            id: ProfileId::parse(row.get::<String>(0)?)?,
            name: row.get(1)?,
            avatar: row.get(2)?,
            role: row.get::<String>(3)?.parse()?,
            created_at: row.get(4)?,
            updated_at: row.get(5)?,
        });
    }
    Ok(profiles)
}

pub async fn active_profile_id() -> Result<ProfileId, ProfileError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|error| ProfileError::Database(error.to_string()))?;
    let mut rows = conn
        .query(
            "SELECT value FROM app_state WHERE key = 'active_profile_id'",
            (),
        )
        .await?;
    let profile_id = rows
        .next()
        .await?
        .map(|row| row.get::<String>(0))
        .transpose()?
        .ok_or(ProfileError::NotFound)?;
    ProfileId::parse(profile_id)
}

pub async fn set_active_profile(profile_id: &ProfileId) -> Result<(), ProfileError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|error| ProfileError::Database(error.to_string()))?;
    let changed = conn
        .execute(
            "UPDATE app_state SET value = ? WHERE key = 'active_profile_id'
             AND EXISTS(SELECT 1 FROM local_profiles WHERE id = ?)",
            (profile_id.as_str(), profile_id.as_str()),
        )
        .await?;
    if changed == 0 {
        return Err(ProfileError::NotFound);
    }
    Ok(())
}

pub async fn setting(profile_id: &ProfileId, key: &str) -> Result<Option<String>, ProfileError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|error| ProfileError::Database(error.to_string()))?;
    let mut rows = conn
        .query(
            "SELECT value FROM profile_settings WHERE profile_id = ? AND key = ?",
            (profile_id.as_str(), key),
        )
        .await?;
    rows.next()
        .await?
        .map(|row| row.get::<String>(0))
        .transpose()
        .map_err(Into::into)
}

pub async fn set_setting(
    profile_id: &ProfileId,
    key: &str,
    value: &str,
) -> Result<(), ProfileError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|error| ProfileError::Database(error.to_string()))?;
    conn.execute(
        "INSERT INTO profile_settings(profile_id, key, value) VALUES (?, ?, ?)
         ON CONFLICT(profile_id, key) DO UPDATE SET value = excluded.value",
        (profile_id.as_str(), key, value),
    )
    .await?;
    Ok(())
}

pub async fn delete_setting(profile_id: &ProfileId, key: &str) -> Result<(), ProfileError> {
    let conn = crate::db::get_conn()
        .await
        .map_err(|error| ProfileError::Database(error.to_string()))?;
    conn.execute(
        "DELETE FROM profile_settings WHERE profile_id = ? AND key = ?",
        (profile_id.as_str(), key),
    )
    .await?;
    Ok(())
}

pub async fn create_profile(
    name: &str,
    role: ProfileRole,
    avatar: Option<&str>,
) -> Result<LocalProfile, ProfileError> {
    let name = validated_name(name)?;
    let id = ProfileId::new();
    let now = chrono::Utc::now().timestamp();
    let conn = crate::db::get_conn()
        .await
        .map_err(|error| ProfileError::Database(error.to_string()))?;
    conn.execute(
        "INSERT INTO local_profiles(id, name, avatar, role, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?)",
        (id.as_str(), name.as_str(), avatar, role.as_db(), now, now),
    )
    .await?;
    Ok(LocalProfile {
        id,
        name,
        avatar: avatar.map(ToOwned::to_owned),
        role,
        created_at: now,
        updated_at: now,
    })
}

pub async fn update_profile(
    profile_id: &ProfileId,
    name: &str,
    role: ProfileRole,
    avatar: Option<&str>,
) -> Result<(), ProfileError> {
    let name = validated_name(name)?;
    let conn = crate::db::get_conn()
        .await
        .map_err(|error| ProfileError::Database(error.to_string()))?;
    let mut rows = conn
        .query(
            "SELECT role FROM local_profiles WHERE id = ?",
            [profile_id.as_str()],
        )
        .await?;
    let current_role = rows
        .next()
        .await?
        .map(|row| row.get::<String>(0))
        .transpose()?
        .ok_or(ProfileError::NotFound)?;
    drop(rows);
    let current_role: ProfileRole = current_role.parse()?;
    if current_role == ProfileRole::Owner && role != ProfileRole::Owner {
        let mut owner_rows = conn
            .query(
                "SELECT COUNT(*) FROM local_profiles WHERE role = 'owner'",
                (),
            )
            .await?;
        let owner_count = owner_rows
            .next()
            .await?
            .map(|row| row.get::<i64>(0))
            .transpose()?
            .unwrap_or_default();
        drop(owner_rows);
        if owner_count <= 1 {
            return Err(ProfileError::LastOwner);
        }
    }
    conn.execute(
        "UPDATE local_profiles SET name = ?, role = ?, avatar = ?, updated_at = ? WHERE id = ?",
        (
            name.as_str(),
            role.as_db(),
            avatar,
            chrono::Utc::now().timestamp(),
            profile_id.as_str(),
        ),
    )
    .await?;
    Ok(())
}

pub async fn delete_profile(profile_id: &ProfileId) -> Result<(), ProfileError> {
    let mut conn = crate::db::get_conn()
        .await
        .map_err(|error| ProfileError::Database(error.to_string()))?;
    let transaction = conn.transaction().await?;
    let mut active_rows = transaction
        .query(
            "SELECT value FROM app_state WHERE key = 'active_profile_id'",
            (),
        )
        .await?;
    let is_active = active_rows
        .next()
        .await?
        .map(|row| row.get::<String>(0))
        .transpose()?
        .is_some_and(|active| active == profile_id.as_str());
    drop(active_rows);
    if is_active {
        return Err(ProfileError::ActiveProfile);
    }
    let mut rows = transaction
        .query(
            "SELECT role FROM local_profiles WHERE id = ?",
            [profile_id.as_str()],
        )
        .await?;
    let role = rows
        .next()
        .await?
        .map(|row| row.get::<String>(0))
        .transpose()?
        .ok_or(ProfileError::NotFound)?;
    drop(rows);
    if role == "owner" {
        let mut owner_rows = transaction
            .query(
                "SELECT COUNT(*) FROM local_profiles WHERE role = 'owner'",
                (),
            )
            .await?;
        let owner_count = owner_rows
            .next()
            .await?
            .map(|row| row.get::<i64>(0))
            .transpose()?
            .unwrap_or_default();
        drop(owner_rows);
        if owner_count <= 1 {
            return Err(ProfileError::LastOwner);
        }
    }
    transaction
        .execute(
            "DELETE FROM local_profiles WHERE id = ?",
            [profile_id.as_str()],
        )
        .await?;
    transaction.commit().await?;
    Ok(())
}

fn validated_name(name: &str) -> Result<String, ProfileError> {
    let name = name.trim();
    let length = name.chars().count();
    if !(1..=48).contains(&length) {
        return Err(ProfileError::InvalidName);
    }
    Ok(name.to_owned())
}
