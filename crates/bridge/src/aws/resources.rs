//! Policy documents, topic rules and Lambda settings: a 1:1 port of infra/modules/{iot,lambda,store}.

use super::names::{Names, RULE_KEYS};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// Tag put on everything that supports tags; `destroy` checks it on resources of unclear origin.
pub const TAG_KEY: &str = "ahb:managed-by";
pub const TAG_VALUE: &str = "aws-setup";

pub const LAMBDA_MEMORY_MB: u32 = 128;
pub const LAMBDA_TIMEOUT_S: u32 = 7;
pub const TABLE_RCU: u32 = 25;
pub const TABLE_WCU: u32 = 25;
pub const HEARTBEAT_MAX_AGE_S: u32 = 180;
pub const RESPONSE_TIMEOUT_MS: u32 = 5500;
pub const LOG_RETENTION_DAYS: u32 = 7;

pub fn trust(service: &str, condition: Option<Value>) -> Value {
    let mut st = json!({
        "Effect": "Allow",
        "Principal": { "Service": service },
        "Action": "sts:AssumeRole",
    });
    if let Some(c) = condition {
        st["Condition"] = c;
    }
    json!({ "Version": "2012-10-17", "Statement": [st] })
}

pub fn rules_trust(n: &Names) -> Value {
    trust(
        "iot.amazonaws.com",
        Some(json!({
            "StringEquals": { "aws:SourceAccount": n.account },
            "ArnLike": { "aws:SourceArn": n.iot_arn(&format!("rule/ahb_{}_*", n.name.replace('-', "_"))) },
        })),
    )
}

pub fn rules_policy(n: &Names) -> Value {
    json!({
        "Version": "2012-10-17",
        "Statement": [
            { "Effect": "Allow", "Action": "dynamodb:PutItem", "Resource": n.table_arn() },
            {
                "Effect": "Allow",
                "Action": ["logs:CreateLogStream", "logs:PutLogEvents"],
                "Resource": log_arns(n, &n.rule_log_group()),
            },
        ],
    })
}

/// Both forms: the log group itself and its streams.
fn log_arns(n: &Names, group: &str) -> Value {
    let a = n.log_group_arn(group);
    json!([a, format!("{a}:*")])
}

pub fn iot_policy(n: &Names) -> Value {
    let t = n.thing();
    let publish: Vec<String> = RULE_KEYS
        .iter()
        .map(|k| n.iot_arn(&format!("topic/$aws/rules/{}", n.rule(k))))
        .collect();
    json!({
        "Version": "2012-10-17",
        "Statement": [
            { "Effect": "Allow", "Action": "iot:Connect", "Resource": n.iot_arn(&format!("client/{t}")) },
            { "Effect": "Allow", "Action": "iot:Subscribe", "Resource": n.iot_arn(&format!("topicfilter/ahb/{t}/req/*")) },
            { "Effect": "Allow", "Action": "iot:Receive", "Resource": n.iot_arn(&format!("topic/ahb/{t}/req/*")) },
            { "Effect": "Allow", "Action": "iot:Publish", "Resource": publish },
        ],
    })
}

pub fn lambda_policy(n: &Names) -> Value {
    let t = n.thing();
    json!({
        "Version": "2012-10-17",
        "Statement": [
            {
                "Effect": "Allow",
                "Action": ["logs:CreateLogStream", "logs:PutLogEvents"],
                "Resource": log_arns(n, &n.lambda_log_group()),
            },
            {
                "Effect": "Allow",
                "Action": [
                    "dynamodb:GetItem", "dynamodb:PutItem", "dynamodb:UpdateItem",
                    "dynamodb:DeleteItem", "dynamodb:BatchGetItem", "dynamodb:Query",
                ],
                "Resource": n.table_arn(),
            },
            { "Effect": "Allow", "Action": "iot:Publish", "Resource": n.iot_arn(&format!("topic/ahb/{t}/req/*")) },
            {
                "Effect": "Allow",
                "Action": ["ssm:GetParameter", "ssm:GetParameters", "ssm:GetParametersByPath"],
                "Resource": format!("arn:aws:ssm:{}:{}:parameter/ahb/{t}/*", n.region, n.account),
            },
            {
                // tofu pins the key behind alias/aws/ssm. That alias exists only after the first
                // SecureString was written, so the wizard allows any key, but only through SSM.
                "Effect": "Allow",
                "Action": "kms:Decrypt",
                "Resource": format!("arn:aws:kms:{}:{}:key/*", n.region, n.account),
                "Condition": { "StringEquals": { "kms:ViaService": format!("ssm.{}.amazonaws.com", n.region) } },
            },
        ],
    })
}

/// What the updater user may do: only this function and its versions/alias.
pub fn updater_policy(n: &Names) -> Value {
    let f = n.function_arn();
    json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Action": [
                "lambda:UpdateFunctionCode", "lambda:PublishVersion",
                "lambda:UpdateAlias", "lambda:GetFunction",
            ],
            "Resource": [f, format!("{f}:*")],
        }],
    })
}

/// Rule definition (`topicRulePayload`) for key `resp`, `hb`, `state` or `disc`.
pub fn rule_payload(n: &Names, key: &str) -> Value {
    let (description, sql) = match key {
        "resp" => (
            "Bridge response to DynamoDB",
            "SELECT *, concat('resp#', id) AS pk, floor(timestamp() / 1000) + 300 AS ttl",
        ),
        "hb" => ("Bridge heartbeat to DynamoDB", "SELECT *, 'hb' AS pk"),
        "state" => ("Bridge state messages to Lambda", "SELECT *"),
        _ => ("Bridge discovery messages to Lambda", "SELECT *"),
    };
    let action = if matches!(key, "resp" | "hb") {
        json!({ "dynamoDBv2": {
            "roleArn": n.role_arn(&n.rules_role()),
            "putItem": { "tableName": n.table() },
        }})
    } else {
        json!({ "lambda": { "functionArn": n.alias_arn() } })
    };
    json!({
        "sql": sql,
        "description": description,
        "ruleDisabled": false,
        "awsIotSqlVersion": "2016-03-23",
        "actions": [action],
        "errorAction": { "cloudwatchLogs": {
            "logGroupName": n.rule_log_group(),
            "roleArn": n.role_arn(&n.rules_role()),
        }},
    })
}

/// Lambda environment, same variables as modules/lambda.
pub fn lambda_env(
    n: &Names,
    iot_endpoint: &str,
    event_gateway_url: &str,
    auto_approve_linking: bool,
    log_level: &str,
) -> Value {
    let mut m = Map::new();
    let mut put = |k: &str, v: String| m.insert(k.into(), Value::String(v));
    put("THING", n.thing().into());
    put("TABLE", n.table());
    put("IOT_DATA_ENDPOINT", iot_endpoint.into());
    put("EVENT_GATEWAY_URL", event_gateway_url.into());
    put("SSM_PREFIX", n.ssm_prefix());
    put("HEARTBEAT_MAX_AGE", HEARTBEAT_MAX_AGE_S.to_string());
    put("RESPONSE_TIMEOUT_MS", RESPONSE_TIMEOUT_MS.to_string());
    put("AUTO_APPROVE_LINKING", auto_approve_linking.to_string());
    put("LOG_LEVEL", log_level.into());
    put("LOG_FORMAT", "json".into());
    // changes with the callers map so that warm instances (which cache SSM) are replaced
    put("CALLERS_SHA", hex::encode(Sha256::digest(CALLERS_JSON)));
    json!({ "Variables": m })
}

/// Initial value of the SSM parameter `callers` (the wizard assigns accounts in HA).
pub const CALLERS_JSON: &str = "{}";

/// Alexa event gateway for the Lambda's region (the skill's region decides it).
pub fn event_gateway(region: &str) -> Option<&'static str> {
    match region {
        "eu-west-1" => Some("https://api.eu.amazonalexa.com/v3/events"),
        "us-east-1" => Some("https://api.amazonalexa.com/v3/events"),
        "us-west-2" => Some("https://api.fe.amazonalexa.com/v3/events"),
        _ => None,
    }
}

pub fn lambda_logging(n: &Names, log_level: &str) -> Value {
    json!({
        "LogFormat": "JSON",
        "ApplicationLogLevel": log_level.to_uppercase(),
        "SystemLogLevel": "WARN",
        "LogGroup": n.lambda_log_group(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Names {
        Names::new("my-home", "eu-west-1", "123456789012").unwrap()
    }

    #[test]
    fn iot_policy_matches_tofu() {
        let p = iot_policy(&names());
        let st = &p["Statement"];
        assert_eq!(
            st[0]["Resource"],
            "arn:aws:iot:eu-west-1:123456789012:client/my-home"
        );
        assert_eq!(
            st[3]["Resource"][2],
            "arn:aws:iot:eu-west-1:123456789012:topic/$aws/rules/ahb_my_home_resp"
        );
    }

    #[test]
    fn rules_match_tofu() {
        let n = names();
        let resp = rule_payload(&n, "resp");
        assert_eq!(
            resp["sql"],
            "SELECT *, concat('resp#', id) AS pk, floor(timestamp() / 1000) + 300 AS ttl"
        );
        assert_eq!(
            resp["actions"][0]["dynamoDBv2"]["putItem"]["tableName"],
            "ahb-my-home"
        );
        let disc = rule_payload(&n, "disc");
        assert_eq!(
            disc["actions"][0]["lambda"]["functionArn"],
            "arn:aws:lambda:eu-west-1:123456789012:function:ahb-my-home:live"
        );
        assert_eq!(
            disc["errorAction"]["cloudwatchLogs"]["logGroupName"],
            "/aws/iot/ahb-my-home-rule-errors"
        );
    }

    #[test]
    fn env_and_gateway() {
        let e = lambda_env(
            &names(),
            "x-ats.iot.eu-west-1.amazonaws.com",
            "https://g",
            false,
            "info",
        );
        assert_eq!(e["Variables"]["AUTO_APPROVE_LINKING"], "false");
        assert_eq!(e["Variables"]["SSM_PREFIX"], "/ahb/my-home/");
        // sha256("{}")
        assert_eq!(
            e["Variables"]["CALLERS_SHA"],
            "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
        );
        assert!(event_gateway("eu-west-1").unwrap().contains(".eu."));
        assert!(event_gateway("ap-south-1").is_none());
    }

    #[test]
    fn updater_is_restricted_to_one_function() {
        let p = updater_policy(&names());
        let s = p.to_string();
        assert!(s.contains("function:ahb-my-home"));
        assert!(!s.contains("\"*\""));
        assert_eq!(p["Statement"][0]["Action"].as_array().unwrap().len(), 4);
    }
}
