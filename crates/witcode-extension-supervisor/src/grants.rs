//! Vendor extension capability table, grants and protocol versions
//! (`ui/vendor/witcode/shared/src/extension-host/capabilities.ts`, `grants.ts`).

use serde::{Deserialize, Serialize};

use crate::errors::ExtensionError;

/// Extension API version (`EXTENSION_API_VERSION` in `manifest.ts`).
pub const EXTENSION_API_VERSION: &str = "1.4.0";

pub const EXTENSION_GRANTS: [&str; 4] = [
    "sessions.read",
    "sessions.write",
    "sessions.fullAccess",
    "notifications",
];

/// Session grant chain, low to high: a higher grant covers lower ones.
const SESSION_GRANT_CHAIN: [ExtensionGrant; 3] = [
    ExtensionGrant::SessionsRead,
    ExtensionGrant::SessionsWrite,
    ExtensionGrant::SessionsFullAccess,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExtensionGrant {
    #[serde(rename = "sessions.read")]
    SessionsRead,
    #[serde(rename = "sessions.write")]
    SessionsWrite,
    #[serde(rename = "sessions.fullAccess")]
    SessionsFullAccess,
    #[serde(rename = "notifications")]
    Notifications,
}

impl ExtensionGrant {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "sessions.read" => Some(Self::SessionsRead),
            "sessions.write" => Some(Self::SessionsWrite),
            "sessions.fullAccess" => Some(Self::SessionsFullAccess),
            "notifications" => Some(Self::Notifications),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SessionsRead => "sessions.read",
            Self::SessionsWrite => "sessions.write",
            Self::SessionsFullAccess => "sessions.fullAccess",
            Self::Notifications => "notifications",
        }
    }
}

/// `grantCovers`: same grant, or a higher session grant covers a lower one.
pub fn grant_covers(held: ExtensionGrant, needed: ExtensionGrant) -> bool {
    if held == needed {
        return true;
    }
    let held_rank = SESSION_GRANT_CHAIN.iter().position(|grant| *grant == held);
    let needed_rank = SESSION_GRANT_CHAIN
        .iter()
        .position(|grant| *grant == needed);
    matches!((held_rank, needed_rank), (Some(h), Some(n)) if h > n)
}

pub fn grants_cover(held: &[ExtensionGrant], needed: Option<ExtensionGrant>) -> bool {
    match needed {
        None => true,
        Some(needed) => held.iter().any(|grant| grant_covers(*grant, needed)),
    }
}

/// Deduplicates grants and drops grants covered by a stronger one.
pub fn normalize_grants(grants: &[ExtensionGrant]) -> Vec<ExtensionGrant> {
    EXTENSION_GRANTS
        .iter()
        .filter_map(|name| ExtensionGrant::parse(name))
        .filter(|grant| {
            grants.contains(grant)
                && !grants
                    .iter()
                    .any(|other| other != grant && grant_covers(*other, *grant))
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CapabilityKind {
    Call,
    Subscribe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolName {
    Sessions,
    Rows,
}

impl ProtocolName {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Sessions => "sessions",
            Self::Rows => "rows",
        }
    }

    pub fn host_version(&self) -> u32 {
        match self {
            // EXTENSION_PROTOCOL_VERSIONS in grants.ts.
            Self::Sessions => 1,
            Self::Rows => 4,
        }
    }
}

/// Declared protocol versions (`ExtensionManifest.protocols`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionProtocols {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u32>,
}

impl ExtensionProtocols {
    pub fn is_empty(&self) -> bool {
        self.sessions.is_none() && self.rows.is_none()
    }

    pub fn declared(&self, name: ProtocolName) -> Option<u32> {
        match name {
            ProtocolName::Sessions => self.sessions,
            ProtocolName::Rows => self.rows,
        }
    }

    /// Missing declaration is treated as compatible; otherwise versions must match.
    pub fn is_compatible(&self, name: ProtocolName) -> bool {
        self.declared(name)
            .map(|version| version == name.host_version())
            .unwrap_or(true)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CapabilityDef {
    pub id: &'static str,
    pub kind: CapabilityKind,
    pub grant: Option<ExtensionGrant>,
    pub protocol: Option<ProtocolName>,
}

use CapabilityKind::{Call, Subscribe};
use ExtensionGrant::{Notifications, SessionsRead, SessionsWrite};
use ProtocolName::{Rows, Sessions};

/// The complete vendor capability table (`EXTENSION_CAPABILITIES`, 34 rows).
pub const CAPABILITIES: &[CapabilityDef] = &[
    CapabilityDef {
        id: "context.get",
        kind: Call,
        grant: None,
        protocol: None,
    },
    CapabilityDef {
        id: "context.onDidChange",
        kind: Subscribe,
        grant: None,
        protocol: None,
    },
    CapabilityDef {
        id: "models.onDidGenerate",
        kind: Subscribe,
        grant: None,
        protocol: None,
    },
    CapabilityDef {
        id: "models.list",
        kind: Call,
        grant: None,
        protocol: None,
    },
    CapabilityDef {
        id: "workbench.visibleSessions",
        kind: Call,
        grant: None,
        protocol: None,
    },
    CapabilityDef {
        id: "workbench.onDidChange",
        kind: Subscribe,
        grant: None,
        protocol: None,
    },
    CapabilityDef {
        id: "workbench.startDraft",
        kind: Call,
        grant: None,
        protocol: None,
    },
    CapabilityDef {
        id: "env.get",
        kind: Call,
        grant: None,
        protocol: None,
    },
    CapabilityDef {
        id: "env.onDidChange",
        kind: Subscribe,
        grant: None,
        protocol: None,
    },
    CapabilityDef {
        id: "settings.get",
        kind: Call,
        grant: None,
        protocol: None,
    },
    CapabilityDef {
        id: "settings.onDidChange",
        kind: Subscribe,
        grant: None,
        protocol: None,
    },
    CapabilityDef {
        id: "sessions.listProjects",
        kind: Call,
        grant: Some(SessionsRead),
        protocol: Some(Sessions),
    },
    CapabilityDef {
        id: "sessions.listSessions",
        kind: Call,
        grant: Some(SessionsRead),
        protocol: Some(Sessions),
    },
    CapabilityDef {
        id: "sessions.readSession",
        kind: Call,
        grant: Some(SessionsRead),
        protocol: Some(Sessions),
    },
    CapabilityDef {
        id: "sessions.waitSessions",
        kind: Call,
        grant: Some(SessionsRead),
        protocol: Some(Sessions),
    },
    CapabilityDef {
        id: "sessions.readRows",
        kind: Call,
        grant: Some(SessionsRead),
        protocol: Some(Rows),
    },
    CapabilityDef {
        id: "sessions.onDidChangeList",
        kind: Subscribe,
        grant: Some(SessionsRead),
        protocol: Some(Sessions),
    },
    CapabilityDef {
        id: "sessions.onDidChangeConversation",
        kind: Subscribe,
        grant: Some(SessionsRead),
        protocol: Some(Sessions),
    },
    CapabilityDef {
        id: "sessions.onDidChangeRows",
        kind: Subscribe,
        grant: Some(SessionsRead),
        protocol: Some(Rows),
    },
    CapabilityDef {
        id: "sessions.onDidChangeInteractions",
        kind: Subscribe,
        grant: Some(SessionsWrite),
        protocol: Some(Rows),
    },
    CapabilityDef {
        id: "sessions.resolveInteraction",
        kind: Call,
        grant: Some(SessionsWrite),
        protocol: Some(Rows),
    },
    CapabilityDef {
        id: "sessions.setPermissionMode",
        kind: Call,
        grant: Some(SessionsWrite),
        protocol: Some(Rows),
    },
    CapabilityDef {
        id: "sessions.createSession",
        kind: Call,
        grant: Some(SessionsWrite),
        protocol: Some(Sessions),
    },
    CapabilityDef {
        id: "sessions.forkSession",
        kind: Call,
        grant: Some(SessionsWrite),
        protocol: Some(Sessions),
    },
    CapabilityDef {
        id: "sessions.sendToSession",
        kind: Call,
        grant: Some(SessionsWrite),
        protocol: Some(Sessions),
    },
    CapabilityDef {
        id: "sessions.interruptSession",
        kind: Call,
        grant: Some(SessionsWrite),
        protocol: Some(Sessions),
    },
    CapabilityDef {
        id: "sessions.renameSession",
        kind: Call,
        grant: Some(SessionsWrite),
        protocol: Some(Sessions),
    },
    CapabilityDef {
        id: "sessions.openSession",
        kind: Call,
        grant: Some(SessionsWrite),
        protocol: Some(Sessions),
    },
    CapabilityDef {
        id: "sessions.setSessionArchived",
        kind: Call,
        grant: Some(SessionsWrite),
        protocol: Some(Sessions),
    },
    CapabilityDef {
        id: "sessions.setSessionPinned",
        kind: Call,
        grant: Some(SessionsWrite),
        protocol: Some(Sessions),
    },
    CapabilityDef {
        id: "settings.update",
        kind: Call,
        grant: None,
        protocol: None,
    },
    CapabilityDef {
        id: "grants.request",
        kind: Call,
        grant: None,
        protocol: None,
    },
    CapabilityDef {
        id: "notifications.show",
        kind: Call,
        grant: Some(Notifications),
        protocol: None,
    },
    CapabilityDef {
        id: "views.open",
        kind: Call,
        grant: None,
        protocol: None,
    },
];

pub fn get_capability(id: &str) -> Option<&'static CapabilityDef> {
    CAPABILITIES.iter().find(|def| def.id == id)
}

/// Declared + effective grant policy for one plugin.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginPolicy {
    pub declared_grants: Vec<ExtensionGrant>,
    pub granted_grants: Vec<ExtensionGrant>,
    pub protocols: ExtensionProtocols,
}

/// Capability gateway gate (vendor §17.3 / §17.6 / §17.7).
///
/// Order of checks: capability exists and has the expected kind, protocol
/// compatibility, manifest declaration, then user grant. Failures use the
/// vendor `ExtensionError` codes.
pub fn authorize_capability(
    policy: &PluginPolicy,
    capability_id: &str,
    expected_kind: CapabilityKind,
) -> Result<&'static CapabilityDef, ExtensionError> {
    let Some(def) = get_capability(capability_id) else {
        return Err(ExtensionError::not_declared(format!(
            "unknown capability: {capability_id}"
        )));
    };
    if def.kind != expected_kind {
        let wanted = match expected_kind {
            CapabilityKind::Call => "call",
            CapabilityKind::Subscribe => "subscribe",
        };
        return Err(ExtensionError::not_declared(format!(
            "capability is not a {wanted} capability: {capability_id}"
        )));
    }
    if let Some(protocol) = def.protocol {
        if !policy.protocols.is_compatible(protocol) {
            let declared = policy
                .protocols
                .declared(protocol)
                .map(|version| version.to_string())
                .unwrap_or_else(|| "unset".to_owned());
            return Err(ExtensionError::new(
                "incompatible",
                format!(
                    "{capability_id} requires protocol {} version {}, plugin declares {declared}",
                    protocol.as_str(),
                    protocol.host_version()
                ),
            ));
        }
    }
    if let Some(grant) = def.grant {
        if !grants_cover(&policy.declared_grants, Some(grant)) {
            return Err(ExtensionError::not_declared(format!(
                "capability {capability_id} requires grant {}, which the plugin manifest does not declare",
                grant.as_str()
            )));
        }
        if !grants_cover(&policy.granted_grants, Some(grant)) {
            return Err(ExtensionError::new(
                "not-granted",
                format!(
                    "capability {capability_id} requires grant {}, which has not been granted",
                    grant.as_str()
                ),
            ));
        }
    }
    Ok(def)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ExtensionGrant::SessionsFullAccess;

    #[test]
    fn capability_table_matches_vendor_size() {
        assert_eq!(CAPABILITIES.len(), 34);
        assert_eq!(get_capability("context.get").unwrap().kind, Call);
        assert_eq!(
            get_capability("notifications.show").unwrap().grant,
            Some(Notifications)
        );
        assert_eq!(
            get_capability("sessions.readRows").unwrap().protocol,
            Some(Rows)
        );
        assert!(get_capability("sessions.unknown").is_none());
    }

    #[test]
    fn grant_chain_and_normalization() {
        assert!(grant_covers(SessionsFullAccess, SessionsWrite));
        assert!(grant_covers(SessionsWrite, SessionsRead));
        assert!(grant_covers(SessionsRead, SessionsRead));
        assert!(!grant_covers(SessionsRead, SessionsWrite));
        assert!(!grant_covers(Notifications, SessionsRead));
        assert_eq!(
            normalize_grants(&[SessionsRead, SessionsWrite, Notifications]),
            vec![SessionsWrite, Notifications]
        );
        assert!(grants_cover(&[], None));
        assert!(grants_cover(&[SessionsWrite], Some(SessionsRead)));
        assert!(!grants_cover(&[], Some(Notifications)));
    }

    #[test]
    fn authorize_checks_kind_protocol_declaration_and_grant() {
        let policy = PluginPolicy {
            declared_grants: vec![SessionsWrite, Notifications],
            granted_grants: vec![SessionsWrite],
            protocols: ExtensionProtocols {
                sessions: Some(1),
                rows: Some(4),
            },
        };
        assert!(authorize_capability(&policy, "context.get", Call).is_ok());
        assert!(authorize_capability(&policy, "sessions.listSessions", Call).is_ok());
        assert!(authorize_capability(&policy, "sessions.onDidChangeList", Subscribe).is_ok());

        let wrong_kind = authorize_capability(&policy, "context.get", Subscribe).unwrap_err();
        assert_eq!(wrong_kind.code, "not-declared");

        let ungranted = authorize_capability(&policy, "notifications.show", Call).unwrap_err();
        assert_eq!(ungranted.code, "not-granted");

        let undeclared_policy = PluginPolicy {
            declared_grants: vec![],
            granted_grants: vec![SessionsRead],
            protocols: ExtensionProtocols::default(),
        };
        let not_declared =
            authorize_capability(&undeclared_policy, "sessions.listSessions", Call).unwrap_err();
        assert_eq!(not_declared.code, "not-declared");

        let incompatible_policy = PluginPolicy {
            declared_grants: vec![SessionsRead],
            granted_grants: vec![SessionsRead],
            protocols: ExtensionProtocols {
                sessions: Some(2),
                rows: Some(4),
            },
        };
        let incompatible =
            authorize_capability(&incompatible_policy, "sessions.listSessions", Call).unwrap_err();
        assert_eq!(incompatible.code, "incompatible");
        // rows capability stays compatible.
        assert!(authorize_capability(&incompatible_policy, "sessions.readRows", Call).is_ok());
    }
}
