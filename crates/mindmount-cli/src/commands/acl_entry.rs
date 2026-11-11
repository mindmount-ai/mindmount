//! `<principal>=<access>`: `user:bob=rw`, `group:eng=r`, `tenant:*=rw`.

use std::str::FromStr;

use mindmount_proto::api::{AclEntry, PrincipalType};

use crate::output::Escaped;

/// The one principal id `tenant` takes: everyone in the tenant.
const EVERYONE: &str = "*";

const EXPECTED: &str = "expected <principal>=<access>: user:<id>, group:<id> or tenant:* \
                        with r or rw (a write needs read, so there is no w alone)";

/// One ACL entry as typed on the command line.
#[derive(Debug, Clone)]
pub struct AclEntryArg(pub AclEntry);

impl FromStr for AclEntryArg {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let invalid = || format!("{EXPECTED}; got {raw:?}");
        let (principal, access) = raw.split_once('=').ok_or_else(invalid)?;
        let (can_read, can_write) = match access {
            "r" => (true, false),
            "rw" => (true, true),
            _ => return Err(invalid()),
        };
        let (principal_type, principal_id) = match principal.split_once(':') {
            Some(("user", id)) if !id.is_empty() => (PrincipalType::User, id),
            Some(("group", id)) if !id.is_empty() => (PrincipalType::Group, id),
            Some(("tenant", EVERYONE)) => (PrincipalType::Tenant, EVERYONE),
            _ => return Err(invalid()),
        };
        Ok(Self(AclEntry {
            principal_type,
            principal_id: principal_id.to_owned(),
            can_read,
            can_write,
        }))
    }
}

/// `user:bob\trw`: the entry as `acl get` prints it.
pub fn entry_line(entry: &AclEntry) -> String {
    let access = match (entry.can_read, entry.can_write) {
        (true, true) => "rw",
        (true, false) => "r",
        (false, true) => "w",
        (false, false) => "-",
    };
    format!(
        "{}:{}\t{access}",
        entry.principal_type,
        Escaped(entry.principal_id.as_str())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(raw: &str) -> AclEntry {
        raw.parse::<AclEntryArg>().unwrap().0
    }

    #[test]
    fn principals_and_access_parse() {
        let bob = parsed("user:bob=rw");
        assert_eq!(bob.principal_type, PrincipalType::User);
        assert_eq!(bob.principal_id, "bob");
        assert!(bob.can_read && bob.can_write);
        let eng = parsed("group:eng=r");
        assert_eq!(eng.principal_type, PrincipalType::Group);
        assert!(eng.can_read && !eng.can_write);
        let everyone = parsed("tenant:*=rw");
        assert_eq!(everyone.principal_type, PrincipalType::Tenant);
        assert_eq!(everyone.principal_id, "*");
    }

    #[test]
    fn malformed_entries_are_rejected() {
        for raw in [
            "user:=r",
            "tenant:acme=r",
            "user:bob=w",
            "user:bob",
            "bob=rw",
            "role:x=r",
        ] {
            assert!(raw.parse::<AclEntryArg>().is_err(), "{raw} was accepted");
        }
    }
}
