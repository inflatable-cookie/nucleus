use std::collections::BTreeSet;

use longhorn_config::{DomainIssue, StorageClass};
use serde::{Deserialize, Serialize};

use crate::{SettingsValue, settings_domains::check};

pub const GITHUB_HOST: &str = "github.com";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitHubAccount {
    pub host: String,
    pub user_id: String,
    pub login: String,
}

impl GitHubAccount {
    #[must_use]
    pub fn id(&self) -> String {
        format!("{}:{}", self.host, self.user_id)
    }

    #[must_use]
    pub fn numeric_id(&self) -> Option<u64> {
        self.user_id
            .parse::<u64>()
            .ok()
            .filter(|id| *id != 0 && id.to_string() == self.user_id)
    }

    #[must_use]
    pub fn valid(&self) -> bool {
        self.host == GITHUB_HOST
            && self.numeric_id().is_some()
            && (1..=100).contains(&self.login.len())
            && self
                .login
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_[]".contains(&byte))
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitHubAccountSettings {
    pub accounts: Vec<GitHubAccount>,
    pub worker_account_id: Option<String>,
    pub reviewer_account_id: Option<String>,
}

impl SettingsValue for GitHubAccountSettings {
    const ID: &'static str = "nucleus.engine.github-accounts";
    const FILE: &'static str = "github-accounts.json";
    const CLASS: StorageClass = StorageClass::UserConfig;

    fn validate(&self) -> Result<(), DomainIssue> {
        let mut ids = BTreeSet::new();
        for (index, account) in self.accounts.iter().enumerate() {
            check(
                account.host == GITHUB_HOST,
                "accounts.host",
                &format!("accounts[{index}].host must be {GITHUB_HOST}"),
            )?;
            check(
                account.numeric_id().is_some(),
                "accounts.userId",
                &format!("accounts[{index}].userId must be a positive canonical integer"),
            )?;
            check(
                (1..=100).contains(&account.login.len())
                    && account
                        .login
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_[]".contains(&byte)),
                "accounts.login",
                &format!("accounts[{index}].login must be a valid GitHub login"),
            )?;
            check(
                ids.insert(account.id()),
                "accounts",
                &format!("accounts[{index}] duplicates an existing GitHub account"),
            )?;
        }
        if let Some(worker) = &self.worker_account_id {
            check(
                ids.contains(worker),
                "workerAccountId",
                "workerAccountId must name a saved GitHub account",
            )?;
        }
        if let Some(reviewer) = &self.reviewer_account_id {
            check(
                ids.contains(reviewer),
                "reviewerAccountId",
                "reviewerAccountId must name a saved GitHub account",
            )?;
        }
        Ok(())
    }
}
