//! Which HA endpoints are exposed, and to which caller. Pure functions.

use crate::config::{Config, HaApiMode};
use ahb_protocol::endpoint_to_entity;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Label data from the HA registries.
#[derive(Debug, Default, Clone)]
pub struct Registry {
    /// label name -> label id
    pub labels: HashMap<String, String>,
    /// entity_id -> label ids (only entities that have labels)
    pub entity_labels: HashMap<String, HashSet<String>>,
    /// entity_id -> HA device id (only entities that belong to a device)
    pub entity_device: HashMap<String, String>,
}

impl Registry {
    /// Builds the registry from the results of `config/label_registry/list`
    /// and `config/entity_registry/list`.
    pub fn from_ha(labels: &Value, entities: &Value) -> Registry {
        let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
        let labels = list(labels)
            .iter()
            .filter_map(|l| Some((text(l, "name")?, text(l, "label_id")?)))
            .collect();
        let entity_labels = list(entities)
            .iter()
            .filter_map(|e| {
                let ids: HashSet<String> = e
                    .get("labels")?
                    .as_array()?
                    .iter()
                    .filter_map(|l| l.as_str().map(str::to_owned))
                    .collect();
                if ids.is_empty() {
                    return None;
                }
                Some((text(e, "entity_id")?, ids))
            })
            .collect();
        let entity_device = list(entities)
            .iter()
            .filter_map(|e| Some((text(e, "entity_id")?, text(e, "device_id")?)))
            .collect();
        Registry {
            labels,
            entity_labels,
            entity_device,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Exposure {
    /// HA endpoint objects, unchanged.
    pub endpoints: Vec<Value>,
    /// endpoint id -> sorted caller names
    pub visibility: BTreeMap<String, Vec<String>>,
}

/// Secondary entity id -> primary endpoint id, from `cookie.ahb_merged` of the endpoints
/// (set by the HA integration when it merges entities of one HA device into one endpoint).
/// The value is a comma-separated string: Alexa cookie values must be strings.
pub fn merged_map(endpoints: &[Value]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for ep in endpoints {
        let Some(primary) = endpoint_id(ep) else {
            continue;
        };
        let Some(list) = ep.pointer("/cookie/ahb_merged").and_then(Value::as_str) else {
            continue;
        };
        for secondary in list.split(',').map(str::trim).filter(|s| s.contains('.')) {
            map.insert(secondary.to_string(), primary.to_string());
        }
    }
    map
}

/// Endpoint whose state must be republished when `entity` changed: the entity's own endpoint
/// if it is exposed, else the primary endpoint it is merged into (if that one is exposed).
pub fn state_target(
    entity: &str,
    visibility: &BTreeMap<String, Vec<String>>,
    merged: &BTreeMap<String, String>,
) -> Option<String> {
    let own = ahb_protocol::entity_to_endpoint(entity);
    if visibility.contains_key(&own) {
        return Some(own);
    }
    merged
        .get(entity)
        .filter(|p| visibility.contains_key(*p))
        .cloned()
}

pub fn endpoint_id(endpoint: &Value) -> Option<&str> {
    endpoint.get("endpointId")?.as_str()
}

/// With the integration (`ha.api = "websocket"`) its Discover response already is the exposure
/// (options `expose_mode` / `exposed_entities` / `excluded_entities`, integration 0.8.0): the bridge
/// does not filter by the expose label. Only REST mode (no integration) uses `ha.expose_label`.
pub fn filters_by_label(cfg: &Config) -> bool {
    cfg.ha.api != HaApiMode::Websocket
}

/// Label names from the config that do not exist in HA (expose label, REST mode only, and caller labels).
pub fn unknown_labels(cfg: &Config, linked: &Linked, reg: &Registry) -> BTreeSet<String> {
    let expose = filters_by_label(cfg).then_some(&cfg.ha.expose_label);
    let wanted = expose
        .into_iter()
        .chain(cfg.callers.values().flat_map(|c| c.labels.iter().flatten()))
        .chain(linked.values().flat_map(|c| c.labels.iter().flatten()));
    wanted
        .filter(|l| !reg.labels.contains_key(*l))
        .cloned()
        .collect()
}

/// A caller assigned to an HA user in the integration (account linking, `docs/linking.md`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LinkedCaller {
    /// HA user the caller's directives run as.
    pub user_id: String,
    /// Label names the caller is restricted to; `None` = everything exposed.
    pub labels: Option<Vec<String>>,
    pub name: Option<String>,
}

/// Linked callers by name (`acct-...`).
pub type Linked = BTreeMap<String, LinkedCaller>;

/// Parses the result of `aws_hass_bridge/callers`. Entries without a `user_id` are skipped.
pub fn parse_linked(result: &Value) -> Linked {
    let Some(map) = result.get("callers").and_then(Value::as_object) else {
        return Linked::new();
    };
    map.iter()
        .filter_map(|(name, c)| {
            let user_id = c.get("user_id")?.as_str()?.to_string();
            let labels = c.get("labels").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(|l| l.as_str().map(String::from))
                    .collect()
            });
            let name_of = c.get("name").and_then(Value::as_str).map(String::from);
            Some((
                name.clone(),
                LinkedCaller {
                    user_id,
                    labels,
                    name: name_of,
                },
            ))
        })
        .collect()
}

/// Names of all effective callers (config callers, then linked callers; config wins), sorted.
pub fn effective_names(cfg: &Config, linked: &Linked) -> Vec<String> {
    let mut names: BTreeSet<&String> = cfg.callers.keys().collect();
    names.extend(linked.keys());
    names.into_iter().cloned().collect()
}

pub fn compute(endpoints: &[Value], reg: &Registry, cfg: &Config, linked: &Linked) -> Exposure {
    let by_label = filters_by_label(cfg);
    let expose_id = reg.labels.get(&cfg.ha.expose_label);
    let no_labels = HashSet::new();
    // caller -> label ids it is restricted to (None = unrestricted)
    let ids_of = |labels: &Option<Vec<String>>| -> Option<HashSet<&String>> {
        labels
            .as_ref()
            .map(|ls| ls.iter().filter_map(|l| reg.labels.get(l)).collect())
    };
    let mut by_name: BTreeMap<&String, Option<HashSet<&String>>> = BTreeMap::new();
    for (name, c) in linked {
        by_name.insert(name, ids_of(&c.labels));
    }
    for (name, c) in &cfg.callers {
        by_name.insert(name, ids_of(&c.labels)); // config wins
    }
    let restrictions: Vec<(&String, Option<HashSet<&String>>)> = by_name.into_iter().collect();

    let mut out = Exposure::default();
    for ep in endpoints {
        let Some(id) = endpoint_id(ep) else { continue };
        let entity = endpoint_to_entity(id);
        let labels = match reg.entity_labels.get(&entity) {
            Some(labels) => labels,
            None if by_label => continue,
            None => &no_labels, // integration decided; only label restricted callers need labels
        };
        if cfg.ha.deny.contains(&entity)
            || (by_label && !expose_id.is_some_and(|e| labels.contains(e)))
        {
            continue;
        }
        let callers: Vec<String> = restrictions
            .iter()
            .filter(|(_, r)| {
                r.as_ref()
                    .is_none_or(|r| r.iter().any(|l| labels.contains(*l)))
            })
            .map(|(name, _)| (*name).clone())
            .collect(); // BTreeMap iteration: already sorted
        if !callers.is_empty() {
            out.visibility.insert(id.to_string(), callers);
            out.endpoints.push(ep.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg(extra: &str) -> Config {
        Config::parse(&format!(
            r#"thing = "t"
[ha]
url = "http://ha"
token_file = "x"
deny = ["switch.denied"]
[callers.alice]
token_file = "a"
[callers.bob]
token_file = "b"
labels = ["Bob"]
{extra}"#
        ))
        .unwrap()
    }

    fn registry() -> Registry {
        let labels = json!([
            {"label_id":"alexa_skill","name":"Alexa Skill"},
            {"label_id":"bob","name":"Bob"}
        ]);
        let entities = json!([
            {"entity_id":"light.a","labels":["alexa_skill"]},
            {"entity_id":"light.b","labels":["alexa_skill","bob"]},
            {"entity_id":"light.c","labels":["bob"]},
            {"entity_id":"switch.denied","labels":["alexa_skill","bob"]},
            {"entity_id":"light.none","labels":[]},
            {"entity_id":"light.nolabels"}
        ]);
        Registry::from_ha(&labels, &entities)
    }

    fn eps(ids: &[&str]) -> Vec<Value> {
        ids.iter()
            .map(|i| json!({"endpointId":i,"friendlyName":i}))
            .collect()
    }

    #[test]
    fn from_ha_parses() {
        let r = registry();
        assert_eq!(r.labels["Bob"], "bob");
        assert_eq!(r.entity_labels.len(), 4);
        assert!(!r.entity_labels.contains_key("light.none"));
    }

    #[test]
    fn rules() {
        let all = eps(&[
            "light#a",
            "light#b",
            "light#c",
            "switch#denied",
            "light#none",
            "light#unknown",
        ]);
        let e = compute(&all, &registry(), &cfg(""), &Linked::new());
        // c lacks the expose label, denied is denied, alice sees everything exposed,
        // bob only light#b (has "Bob" label)
        assert_eq!(e.visibility["light#a"], ["alice"]);
        assert_eq!(e.visibility["light#b"], ["alice", "bob"]);
        assert_eq!(e.visibility.len(), 2);
        assert_eq!(e.endpoints, eps(&["light#a", "light#b"]));
    }

    fn ws_cfg() -> Config {
        let mut c = cfg("");
        c.ha.api = HaApiMode::Websocket;
        c
    }

    #[test]
    fn ws_mode_exposes_everything_the_integration_returns() {
        let all = eps(&[
            "light#a",
            "light#c",
            "switch#denied",
            "light#none",
            "sensor#unregistered",
        ]);
        let e = compute(&all, &registry(), &ws_cfg(), &Linked::new());
        // no expose label needed; only the bridge deny list applies
        assert_eq!(e.visibility["light#a"], ["alice"]);
        assert_eq!(e.visibility["light#c"], ["alice", "bob"]);
        assert_eq!(e.visibility["light#none"], ["alice"]);
        assert_eq!(e.visibility["sensor#unregistered"], ["alice"]);
        assert!(!e.visibility.contains_key("switch#denied"));
        // caller label restrictions still apply (bob: label "Bob" only)
        assert_eq!(e.visibility["light#a"], ["alice"]);
        assert!(!e.visibility["light#none"].contains(&"bob".to_string()));
    }

    #[test]
    fn ws_mode_ignores_the_expose_label_in_unknown_labels() {
        let mut c = ws_cfg();
        c.ha.expose_label = "Missing".into();
        assert!(unknown_labels(&c, &Linked::new(), &registry()).is_empty());
        c.ha.api = HaApiMode::Http;
        assert!(unknown_labels(&c, &Linked::new(), &registry()).contains("Missing"));
    }

    #[test]
    fn caller_only_restricted_drops_unseen() {
        let mut c = cfg("");
        c.callers.get_mut("alice").unwrap().labels = Some(vec!["Bob".into()]);
        let e = compute(
            &eps(&["light#a", "light#b"]),
            &registry(),
            &c,
            &Linked::new(),
        );
        assert_eq!(e.visibility.keys().collect::<Vec<_>>(), ["light#b"]);
        assert_eq!(e.endpoints.len(), 1);
    }

    fn linked(labels: Option<&[&str]>) -> Linked {
        Linked::from([(
            "acct-1".to_string(),
            LinkedCaller {
                user_id: "u1".into(),
                labels: labels.map(|l| l.iter().map(|s| s.to_string()).collect()),
                name: Some("Bob".into()),
            },
        )])
    }

    #[test]
    fn linked_callers_all_or_by_label() {
        let all = eps(&["light#a", "light#b"]);
        let e = compute(&all, &registry(), &cfg(""), &linked(None));
        assert_eq!(e.visibility["light#a"], ["acct-1", "alice"]);
        assert_eq!(e.visibility["light#b"], ["acct-1", "alice", "bob"]);
        let e = compute(&all, &registry(), &cfg(""), &linked(Some(&["Bob"])));
        assert_eq!(e.visibility["light#a"], ["alice"]);
        assert_eq!(e.visibility["light#b"], ["acct-1", "alice", "bob"]);
        // restricted to nothing: sees nothing
        let e = compute(&all, &registry(), &cfg(""), &linked(Some(&[])));
        assert_eq!(e.visibility["light#b"], ["alice", "bob"]);
        // config wins on a name clash
        let mut l = linked(None);
        l.insert("bob".into(), l["acct-1"].clone());
        let e = compute(&eps(&["light#a"]), &registry(), &cfg(""), &l);
        assert_eq!(e.visibility["light#a"], ["acct-1", "alice"]);
        assert!(unknown_labels(&cfg(""), &linked(Some(&["Nope"])), &registry()).contains("Nope"));
    }

    #[test]
    fn parse_callers_result() {
        let r = json!({"callers": {
            "acct-1": {"user_id": "u1", "labels": null, "name": "Bob"},
            "acct-2": {"user_id": "u2", "labels": ["A", "B"]},
            "acct-3": {"labels": null}
        }});
        let l = parse_linked(&r);
        assert_eq!(l.len(), 2);
        assert_eq!(l["acct-1"].labels, None);
        assert_eq!(l["acct-1"].name.as_deref(), Some("Bob"));
        assert_eq!(
            l["acct-2"].labels,
            Some(vec!["A".to_string(), "B".to_string()])
        );
        assert_eq!(l["acct-2"].user_id, "u2");
        assert!(parse_linked(&json!(null)).is_empty());
    }

    #[test]
    fn unknown_labels_match_nothing() {
        let mut c = cfg("");
        c.callers.get_mut("bob").unwrap().labels = Some(vec!["Nope".into()]);
        assert_eq!(
            unknown_labels(&c, &Linked::new(), &registry()),
            BTreeSet::from(["Nope".to_string()])
        );
        let e = compute(
            &eps(&["light#a", "light#b"]),
            &registry(),
            &c,
            &Linked::new(),
        );
        assert_eq!(e.visibility["light#b"], ["alice"]);
        // unknown expose label exposes nothing
        c.ha.expose_label = "Missing".into();
        assert!(
            compute(&eps(&["light#a"]), &registry(), &c, &Linked::new())
                .endpoints
                .is_empty()
        );
        assert!(unknown_labels(&c, &Linked::new(), &registry()).contains("Missing"));
    }

    #[test]
    fn empty_label_list_sees_nothing() {
        let mut c = cfg("");
        c.callers.get_mut("bob").unwrap().labels = Some(vec![]);
        let e = compute(&eps(&["light#b"]), &registry(), &c, &Linked::new());
        assert_eq!(e.visibility["light#b"], ["alice"]);
    }

    #[test]
    fn endpoints_are_unchanged_and_endpointless_skipped() {
        let ep = json!({"endpointId":"light#a","capabilities":[{"x":1}],"cookie":{}});
        let e = compute(
            &[ep.clone(), json!({"nope":1})],
            &registry(),
            &cfg(""),
            &Linked::new(),
        );
        assert_eq!(e.endpoints, vec![ep]);
    }

    #[test]
    fn merged_map_reads_cookie() {
        let eps = [
            json!({"endpointId":"climate#buero","cookie":{"ahb_merged":"sensor.buero_hum,switch.buero_boost"}}),
            json!({"endpointId":"light#a","cookie":{}}),
            json!({"endpointId":"light#b"}),
            json!({"endpointId":"light#c","cookie":{"ahb_merged":["sensor.list_is_ignored"]}}),
            json!({"cookie":{"ahb_merged":"sensor.x"}}),
        ];
        let m = merged_map(&eps);
        assert_eq!(m.len(), 2);
        assert_eq!(m["sensor.buero_hum"], "climate#buero");
        assert_eq!(m["switch.buero_boost"], "climate#buero");
    }

    #[test]
    fn state_target_routing() {
        let vis: BTreeMap<String, Vec<String>> = [("climate#buero", vec!["alice".to_string()])]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        let merged = merged_map(&[
            json!({"endpointId":"climate#buero","cookie":{"ahb_merged":"sensor.hum"}}),
            json!({"endpointId":"light#hidden","cookie":{"ahb_merged":"sensor.other"}}),
        ]);
        // own endpoint wins
        assert_eq!(
            state_target("climate.buero", &vis, &merged).as_deref(),
            Some("climate#buero")
        );
        // secondary -> primary
        assert_eq!(
            state_target("sensor.hum", &vis, &merged).as_deref(),
            Some("climate#buero")
        );
        // primary not visible -> nothing
        assert_eq!(state_target("sensor.other", &vis, &merged), None);
        // unknown entity
        assert_eq!(state_target("sensor.unknown", &vis, &merged), None);
    }
}
