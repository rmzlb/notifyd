//! An authenticated project owns its APNs topics. No bundle, environment
//! or provider key is ever selected from the content of a notification.
use super::{ApnsConfig, ApnsConnector};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::Arc,
};

#[derive(Default, Clone, Deserialize)]
#[serde(try_from = "HashMap<String, Vec<ApnsConfig>>")]
pub struct AppleProjects(HashMap<String, Vec<Arc<ApnsConnector>>>);

impl fmt::Debug for AppleProjects {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppleProjects")
            .field("count", &self.0.len())
            .finish()
    }
}

impl TryFrom<HashMap<String, Vec<ApnsConfig>>> for AppleProjects {
    type Error = &'static str;

    fn try_from(entries: HashMap<String, Vec<ApnsConfig>>) -> Result<Self, Self::Error> {
        let mut registry = Self::default();
        let mut owners = HashSet::new();
        for (project, configs) in entries {
            if project.trim().is_empty() || configs.is_empty() {
                return Err("Missing APNs project or application");
            }
            let mut apps = Vec::new();
            for mut config in configs {
                if config.topic.is_empty()
                    || config.topic.len() > 255
                    || !config
                        .topic
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
                    || config.key_id.trim().is_empty()
                    || config.team_id.trim().is_empty()
                {
                    return Err("Invalid APNs project credentials or topic");
                }
                if !owners.insert((config.topic.clone(), config.sandbox)) {
                    return Err("Duplicate APNs topic and environment");
                }
                config.private_key_pem = config.private_key_pem.replace("\\n", "\n");
                let connector =
                    ApnsConnector::new(config).map_err(|_| "Invalid APNs project signing key")?;
                apps.push(Arc::new(connector));
            }
            registry.0.insert(project, apps);
        }
        Ok(registry)
    }
}

impl AppleProjects {
    pub fn from_env() -> anyhow::Result<Self> {
        match std::env::var("APNS_PROJECTS_JSON") {
            Ok(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw)
                .map_err(|_| anyhow::anyhow!("Invalid APNS_PROJECTS_JSON configuration")),
            Err(std::env::VarError::NotUnicode(_)) => {
                anyhow::bail!("Invalid APNS_PROJECTS_JSON encoding")
            }
            _ => Ok(Self::default()),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn has(&self, project: &str) -> bool {
        self.0.contains_key(project)
    }

    pub fn connector(&self, project: &str, topic: &str, sandbox: bool) -> Option<&ApnsConnector> {
        self.0
            .get(project)?
            .iter()
            .find(|app| app.config.topic == topic && app.config.sandbox == sandbox)
            .map(Arc::as_ref)
    }

    #[cfg(test)]
    pub(crate) fn use_test_server(&mut self, project: &str, url: String) {
        let app = self.0.get_mut(project).unwrap().first_mut().unwrap();
        *app = Arc::new(ApnsConnector::with_base_url(app.config.clone(), Some(url)).unwrap());
    }
}
