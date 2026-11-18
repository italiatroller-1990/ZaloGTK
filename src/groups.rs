//! Pure helpers for the group-details panel: member roles out of the raw
//! `getmg-v2` answer. No GTK — unit-testable.

use std::collections::HashMap;

use serde_json::Value;

/// A member's role in a group, when the group info says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Admin,
    Deputy,
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Role::Admin => "Admin",
            Role::Deputy => "Deputy",
        }
    }
}

/// Read the admin/deputy roles out of one `gridInfoMap[<id>]` entry. Zalo's
/// answer has carried several spellings over time (`creatorId`, `adminIds`,
/// `deputyIds`, per-member `role`), so all known shapes are checked
/// defensively; unknown shapes simply yield no roles.
pub fn roles_from_raw(info: &Value) -> HashMap<String, Role> {
    let mut roles = HashMap::new();
    let id_str = |v: &Value| -> Option<String> {
        v.as_str()
            .map(|s| s.trim_end_matches("_0").to_string())
            .or_else(|| v.as_u64().map(|n| n.to_string()))
            .filter(|s| !s.is_empty() && s != "0")
    };
    if let Some(creator) = id_str(&info["creatorId"]) {
        roles.insert(creator, Role::Admin);
    }
    for key in ["adminIds", "admins", "adminList"] {
        for v in info[key].as_array().into_iter().flatten() {
            if let Some(id) = id_str(v) {
                roles.insert(id, Role::Admin);
            }
        }
    }
    for key in ["deputyIds", "deputies", "deputyList"] {
        for v in info[key].as_array().into_iter().flatten() {
            if let Some(id) = id_str(v) {
                roles.entry(id).or_insert(Role::Deputy);
            }
        }
    }
    // Per-member role flags inside currentMems, when present.
    for m in info["currentMems"].as_array().into_iter().flatten() {
        let Some(id) = id_str(&m["id"]) else { continue };
        match m["role"].as_str().map(|r| r.to_ascii_lowercase()) {
            Some(r) if r.contains("admin") || r == "1" || r == "owner" => {
                roles.insert(id, Role::Admin);
            }
            Some(r) if r.contains("deputy") || r == "2" => {
                roles.entry(id).or_insert(Role::Deputy);
            }
            _ => {}
        }
    }
    roles
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn roles_are_read_from_the_known_shapes() {
        let info = json!({
            "creatorId": "100",
            "adminIds": ["200", "300_0"],
            "deputyIds": ["400"],
            "currentMems": [
                {"id": "500", "role": "admin"},
                {"id": "600", "role": "deputy"},
            ]
        });
        let roles = roles_from_raw(&info);
        assert_eq!(roles.get("100"), Some(&Role::Admin));
        assert_eq!(roles.get("200"), Some(&Role::Admin));
        assert_eq!(
            roles.get("300"),
            Some(&Role::Admin),
            "_0 suffix is stripped"
        );
        assert_eq!(roles.get("400"), Some(&Role::Deputy));
        assert_eq!(roles.get("500"), Some(&Role::Admin));
        assert_eq!(roles.get("600"), Some(&Role::Deputy));
        assert_eq!(roles.get("700"), None);
    }

    #[test]
    fn missing_or_unknown_fields_yield_no_roles() {
        assert!(roles_from_raw(&json!({})).is_empty());
        assert!(roles_from_raw(&json!({"creatorId": 0})).is_empty());
        assert!(roles_from_raw(&Value::Null).is_empty());
    }

    #[test]
    fn deputy_does_not_override_admin() {
        let info = json!({"adminIds": ["1"], "deputyIds": ["1"]});
        assert_eq!(roles_from_raw(&info).get("1"), Some(&Role::Admin));
    }
}
