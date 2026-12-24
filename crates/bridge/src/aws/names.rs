//! Resource names and ARNs, derived from the setup name exactly like the OpenTofu modules do
//! (`var.thing` = `name`).

use anyhow::{Result, bail};

/// Longest accepted name: the longest derived IAM name is `ahb-<name>-iot-rules` (64 characters max).
const MAX_NAME: usize = 48;

pub const RULE_KEYS: [&str; 4] = ["disc", "hb", "resp", "state"];

#[derive(Debug, Clone)]
pub struct Names {
    pub name: String,
    pub region: String,
    pub account: String,
}

impl Names {
    pub fn new(name: &str, region: &str, account: &str) -> Result<Self> {
        let ok = !name.is_empty()
            && name.len() <= MAX_NAME
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !ok {
            bail!("name must match ^[a-z0-9-]{{1,{MAX_NAME}}}$");
        }
        Ok(Names {
            name: name.into(),
            region: region.into(),
            account: account.into(),
        })
    }

    /// IoT thing name.
    pub fn thing(&self) -> &str {
        &self.name
    }
    pub fn table(&self) -> String {
        format!("ahb-{}", self.name)
    }
    pub fn function(&self) -> String {
        format!("ahb-{}", self.name)
    }
    pub fn iot_policy(&self) -> String {
        format!("ahb-{}", self.name)
    }
    pub fn lambda_role(&self) -> String {
        format!("ahb-{}-lambda", self.name)
    }
    pub fn rules_role(&self) -> String {
        format!("ahb-{}-iot-rules", self.name)
    }
    pub fn updater_user(&self) -> String {
        format!("ahb-{}-updater", self.name)
    }
    pub fn lambda_log_group(&self) -> String {
        format!("/aws/lambda/ahb-{}", self.name)
    }
    pub fn rule_log_group(&self) -> String {
        format!("/aws/iot/ahb-{}-rule-errors", self.name)
    }
    pub fn ssm_prefix(&self) -> String {
        format!("/ahb/{}/", self.name)
    }
    /// Topic rule name: `ahb_<thing with - as _>_<key>`.
    pub fn rule(&self, key: &str) -> String {
        format!("ahb_{}_{key}", self.name.replace('-', "_"))
    }

    fn arn(&self, service: &str, rest: &str) -> String {
        format!("arn:aws:{service}:{}:{}:{rest}", self.region, self.account)
    }
    pub fn iot_arn(&self, rest: &str) -> String {
        self.arn("iot", rest)
    }
    pub fn table_arn(&self) -> String {
        self.arn("dynamodb", &format!("table/{}", self.table()))
    }
    pub fn function_arn(&self) -> String {
        self.arn("lambda", &format!("function:{}", self.function()))
    }
    pub fn alias_arn(&self) -> String {
        format!("{}:live", self.function_arn())
    }
    pub fn log_group_arn(&self, group: &str) -> String {
        self.arn("logs", &format!("log-group:{group}"))
    }
    pub fn role_arn(&self, role: &str) -> String {
        format!("arn:aws:iam::{}:role/{role}", self.account)
    }
    pub fn cert_arn(&self, id: &str) -> String {
        self.iot_arn(&format!("cert/{id}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_names() {
        let n = Names::new("my-home", "eu-west-1", "123456789012").unwrap();
        assert_eq!(n.rule("resp"), "ahb_my_home_resp");
        assert_eq!(n.lambda_role(), "ahb-my-home-lambda");
        assert_eq!(
            n.alias_arn(),
            "arn:aws:lambda:eu-west-1:123456789012:function:ahb-my-home:live"
        );
        assert_eq!(n.ssm_prefix(), "/ahb/my-home/");
    }

    #[test]
    fn name_validation() {
        assert!(Names::new("", "r", "a").is_err());
        assert!(Names::new("Upper", "r", "a").is_err());
        assert!(Names::new("a_b", "r", "a").is_err());
        assert!(Names::new(&"a".repeat(49), "r", "a").is_err());
        assert!(Names::new(&"a".repeat(48), "r", "a").is_ok());
    }
}
