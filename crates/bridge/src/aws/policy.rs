//! Least-privilege IAM policy for the access key that runs setup, update checks and teardown.

use serde_json::{Value, json};

/// `name`: scope the policy to one setup name; `None` allows every `ahb-*` / thing name.
/// Region and account are wildcards, because the user creates the key before the setup knows them.
pub fn bootstrap_policy(name: Option<&str>) -> Value {
    let n = name.unwrap_or("*");
    let us = name.map_or("*".to_string(), |n| n.replace('-', "_"));
    let a = |service: &str, rest: String| format!("arn:aws:{service}:*:*:{rest}");
    let iam = |rest: String| format!("arn:aws:iam::*:{rest}");
    // exact names for one setup, so that `ahb-a-*` cannot reach the resources of setup `a-b`
    let role_arns: Vec<String> = if name.is_some() {
        vec![
            iam(format!("role/ahb-{n}-lambda")),
            iam(format!("role/ahb-{n}-iot-rules")),
        ]
    } else {
        vec![iam("role/ahb-*".into())]
    };
    let user_arn = if name.is_some() {
        iam(format!("user/ahb-{n}-updater"))
    } else {
        iam("user/ahb-*".into())
    };
    let mut iam_arns = role_arns.clone();
    iam_arns.push(user_arn);
    let log = |g: String| {
        [
            a("logs", format!("log-group:{g}")),
            a("logs", format!("log-group:{g}:*")),
        ]
    };
    let log_resources: Vec<String> = log(format!("/aws/lambda/ahb-{n}"))
        .into_iter()
        .chain(log(format!("/aws/iot/ahb-{n}-rule-errors")))
        .collect();
    json!({
        "Version": "2012-10-17",
        "Statement": [
            {
                "Sid": "IamRolesAndUpdaterUser",
                "Effect": "Allow",
                "Action": [
                    "iam:CreateRole", "iam:GetRole", "iam:DeleteRole",
                    "iam:PutRolePolicy", "iam:DeleteRolePolicy",
                    "iam:CreateUser", "iam:GetUser", "iam:DeleteUser",
                    "iam:PutUserPolicy", "iam:DeleteUserPolicy",
                    "iam:CreateAccessKey", "iam:ListAccessKeys", "iam:DeleteAccessKey",
                    "iam:TagRole", "iam:TagUser",
                ],
                "Resource": iam_arns,
            },
            {
                "Sid": "PassOnlyTheSetupRoles",
                "Effect": "Allow",
                "Action": "iam:PassRole",
                "Resource": role_arns,
                "Condition": { "StringEquals": { "iam:PassedToService": ["lambda.amazonaws.com", "iot.amazonaws.com"] } },
            },
            {
                "Sid": "Lambda",
                "Effect": "Allow",
                "Action": [
                    "lambda:CreateFunction", "lambda:DeleteFunction", "lambda:GetFunction",
                    "lambda:UpdateFunctionCode", "lambda:UpdateFunctionConfiguration",
                    "lambda:PublishVersion", "lambda:CreateAlias", "lambda:UpdateAlias", "lambda:GetAlias",
                    "lambda:AddPermission", "lambda:RemovePermission", "lambda:GetPolicy",
                    "lambda:TagResource", "lambda:ListTags",
                ],
                "Resource": [
                    a("lambda", format!("function:ahb-{n}")),
                    a("lambda", format!("function:ahb-{n}:*")),
                ],
            },
            {
                "Sid": "IotThingPolicyCertificateRules",
                "Effect": "Allow",
                "Action": [
                    "iot:CreatePolicy", "iot:GetPolicy", "iot:DeletePolicy",
                    "iot:AttachPolicy", "iot:DetachPolicy",
                    "iot:CreateThing", "iot:DescribeThing", "iot:DeleteThing",
                    "iot:AttachThingPrincipal", "iot:DetachThingPrincipal", "iot:ListThingPrincipals",
                    "iot:DescribeCertificate", "iot:UpdateCertificate", "iot:DeleteCertificate",
                    "iot:CreateTopicRule", "iot:ReplaceTopicRule", "iot:GetTopicRule", "iot:DeleteTopicRule",
                    "iot:CreatePolicyVersion", "iot:ListPolicyVersions", "iot:DeletePolicyVersion",
                    "iot:TagResource",
                ],
                "Resource": [
                    a("iot", format!("policy/ahb-{n}")),
                    a("iot", format!("thing/{}", if name.is_some() { n } else { "*" })),
                    a("iot", "cert/*".into()),
                    a("iot", format!("rule/ahb_{us}_disc")),
                    a("iot", format!("rule/ahb_{us}_hb")),
                    a("iot", format!("rule/ahb_{us}_resp")),
                    a("iot", format!("rule/ahb_{us}_state")),
                ],
            },
            {
                "Sid": "IotAccountLevel",
                "Effect": "Allow",
                "Action": ["iot:CreateCertificateFromCsr", "iot:DescribeEndpoint", "iot:ListCertificates"],
                "Resource": "*",
            },
            {
                "Sid": "DynamoDb",
                "Effect": "Allow",
                "Action": [
                    "dynamodb:CreateTable", "dynamodb:DescribeTable", "dynamodb:DeleteTable",
                    "dynamodb:DescribeTimeToLive", "dynamodb:UpdateTimeToLive", "dynamodb:TagResource",
                ],
                "Resource": a("dynamodb", format!("table/ahb-{n}")),
            },
            {
                "Sid": "LogGroups",
                "Effect": "Allow",
                "Action": ["logs:CreateLogGroup", "logs:PutRetentionPolicy", "logs:DeleteLogGroup", "logs:TagResource"],
                "Resource": log_resources,
            },
            {
                "Sid": "LogGroupListing",
                "Effect": "Allow",
                "Action": "logs:DescribeLogGroups",
                "Resource": "*",
            },
            {
                "Sid": "SsmParameters",
                "Effect": "Allow",
                "Action": ["ssm:PutParameter", "ssm:GetParameter", "ssm:DeleteParameter"],
                "Resource": a("ssm", format!("parameter/ahb/{n}/*")),
            },
            {
                "Sid": "SecureStringKey",
                "Effect": "Allow",
                "Action": ["kms:Encrypt", "kms:Decrypt", "kms:GenerateDataKey", "kms:DescribeKey"],
                "Resource": a("kms", "key/*".into()),
                "Condition": { "StringLike": { "kms:ViaService": "ssm.*.amazonaws.com" } },
            },
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_and_scoped() {
        let p = bootstrap_policy(Some("my-home"));
        assert_eq!(p["Version"], "2012-10-17");
        let text = p.to_string();
        assert!(text.contains("role/ahb-my-home-lambda"));
        assert!(!text.contains("role/ahb-my-home-*"));
        assert!(text.contains("rule/ahb_my_home_resp"));
        assert!(text.contains("thing/my-home"));
        // no wildcard actions
        for st in p["Statement"].as_array().unwrap() {
            let actions = st["Action"].to_string();
            assert!(!actions.contains("*"), "{actions}");
        }
        // size limit for an inline user policy is 2048 non-whitespace chars; a managed policy allows 6144
        assert!(serde_json::to_string(&p).unwrap().len() < 6144);
        assert!(bootstrap_policy(None).to_string().contains("role/ahb-*"));
    }
}
