//! One record per person (VISION.md A21).
//!
//! An app used to make its own user for everyone who signed in, so one person
//! was a stranger in each. A person is now one row in `people`, found by how
//! they proved who they are: the pair (issuer, subject) of a verified sign-in.
//! An amux Cloud account is an issuer like any other, so a workspace that uses
//! it for single sign-on sees the same pair every other workspace sees.
//!
//! An email address finds a person only once, when a second way to sign in is
//! first seen and both proved that address. It never does when the person
//! already has another subject at that issuer: the address was given to someone
//! else, and they are a new person. An app's own email sign-up proves nothing
//! about an address, so it makes no person at all.
//!
//! The person's id is this workspace's own. [`global_id`] is the one every
//! workspace works out alike, from the pair itself, with nothing to exchange.

use rusqlite::{params, Connection, OptionalExtension};

/// The issuer of a member whose invite was made for their address.
pub(crate) const MEMBER: &str = "amux:member";

/// A verified sign-in.
pub(crate) struct Proof<'a> {
    pub issuer: &'a str,
    pub subject: &'a str,
    pub email: &'a str,
    pub name: &'a str,
    /// The issuer vouches for the address, so it may join an existing person.
    pub email_proven: bool,
}

/// The person `p` proves, made at their first sign-in. Runs inside a write.
pub(crate) fn resolve(conn: &Connection, p: &Proof<'_>, at: i64) -> rusqlite::Result<String> {
    let known: Option<String> = conn
        .query_row("SELECT person_id FROM person_identities WHERE issuer = ?1 AND subject = ?2", [p.issuer, p.subject], |r| r.get(0))
        .optional()?;
    let (id, how) = match known {
        Some(id) => (id, "known"),
        None => {
            let same_address: Option<String> = if p.email_proven {
                conn.query_row(
                    "SELECT id FROM people WHERE lower(email) = lower(?1)
                       AND NOT EXISTS (SELECT 1 FROM person_identities i WHERE i.person_id = people.id AND i.issuer = ?2)
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                    [p.email, p.issuer],
                    |r| r.get(0),
                )
                .optional()?
            } else {
                None
            };
            let how = if same_address.is_some() { "linked" } else { "new" };
            let id = match same_address {
                Some(id) => id,
                None => {
                    let id = format!("per_{}", ulid::Ulid::new().to_string().to_lowercase());
                    conn.execute("INSERT INTO people (id, email, name, created_at) VALUES (?1, ?2, ?3, ?4)", params![id, p.email, p.name, at])?;
                    id
                }
            };
            conn.execute(
                "INSERT INTO person_identities (issuer, subject, person_id, email, created_at, last_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![p.issuer, p.subject, id, p.email, at],
            )?;
            (id, how)
        }
    };
    conn.execute(
        "UPDATE person_identities SET last_at = ?3, email = ?4 WHERE issuer = ?1 AND subject = ?2",
        params![p.issuer, p.subject, at, p.email],
    )?;
    if p.email_proven {
        conn.execute("UPDATE people SET email = ?2, name = CASE WHEN ?3 = '' THEN name ELSE ?3 END WHERE id = ?1", params![id, p.email, p.name])?;
    }
    if how != "known" {
        tracing::info!(target: "amux::people", person = %id, issuer = %p.issuer, how, measured = true, n_considered = 1,
            verdict = "person_identity_added", "a way to sign in was tied to a person");
    }
    Ok(id)
}

/// The id `person` has in every workspace they enter through the same issuer,
/// from the way they signed in last. `None` for someone who only ever came by
/// an invite: a member id means nothing outside this workspace.
pub(crate) fn global_id(conn: &Connection, person: &str) -> rusqlite::Result<Option<String>> {
    use sha2::{Digest, Sha256};
    let pair: Option<(String, String)> = conn
        .query_row(
            "SELECT issuer, subject FROM person_identities WHERE person_id = ?1 AND issuer <> ?2 AND subject <> ''
             ORDER BY last_at DESC, issuer LIMIT 1",
            [person, MEMBER],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    // The length keeps one pair's bytes from spelling another's.
    Ok(pair.map(|(iss, sub)| format!("gpr_{}", &hex::encode(Sha256::digest(format!("{}:{iss}{sub}", iss.len())))[..40])))
}

/// The person behind a member session, for one that names none yet: the member
/// is the proof. The caller has checked that their address is proven.
pub(crate) fn of_session(conn: &Connection, token: &str, member_id: &str, at: i64) -> rusqlite::Result<String> {
    if let Some(id) = conn.query_row("SELECT person_id FROM org_invites WHERE token = ?1", [token], |r| r.get::<_, Option<String>>(0)).optional()?.flatten() {
        return Ok(id);
    }
    let (email, name): (String, String) =
        conn.query_row("SELECT email, COALESCE(name, '') FROM org_members WHERE id = ?1", [member_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let id = resolve(conn, &Proof { issuer: MEMBER, subject: member_id, email: &email, name: &name, email_proven: true }, at)?;
    conn.execute("UPDATE org_invites SET person_id = ?2 WHERE token = ?1", [token, &id])?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE org_invites (token TEXT PRIMARY KEY); CREATE TABLE org_members (id TEXT PRIMARY KEY, email TEXT, name TEXT);").unwrap();
        c.execute_batch(include_str!("../../migrations/20261226064957_people.sql")).unwrap();
        c
    }

    fn who(c: &Connection, issuer: &str, subject: &str, email: &str, email_proven: bool) -> String {
        resolve(c, &Proof { issuer, subject, email, name: "", email_proven }, 1).unwrap()
    }

    #[test]
    fn one_person_keeps_one_id_through_a_new_address_and_a_second_way_in() {
        let c = db();
        let a = who(&c, "https://cloud", "s1", "a@x.io", true);
        assert_eq!(who(&c, MEMBER, "m1", "A@x.io", true), a, "a second proof of the same address");
        assert_eq!(who(&c, "https://cloud", "s1", "new@x.io", true), a, "the subject names them, not the address");
        assert_eq!(c.query_row("SELECT email FROM people", [], |r| r.get::<_, String>(0)).unwrap(), "new@x.io");
    }

    #[test]
    fn a_reassigned_address_is_a_new_person() {
        let c = db();
        let old = who(&c, "https://cloud", "s1", "sales@x.io", true);
        let new = who(&c, "https://cloud", "s2", "sales@x.io", true);
        assert_ne!(old, new);
        assert_eq!(who(&c, "https://cloud", "s1", "sales@x.io", true), old);
    }

    #[test]
    fn an_address_nobody_proved_joins_no_one() {
        let c = db();
        let a = who(&c, "https://cloud", "s1", "a@x.io", true);
        assert_ne!(who(&c, "https://loose", "z", "a@x.io", false), a);
    }

    #[test]
    fn two_workspaces_know_one_person_by_the_same_global_id() {
        let (here, there) = (db(), db());
        // Invited here first, straight through the account there.
        let a = who(&here, MEMBER, "m1", "a@x.io", true);
        assert_eq!(global_id(&here, &a).unwrap(), None, "an invite says nothing elsewhere");
        assert_eq!(who(&here, "https://cloud", "s1", "a@x.io", true), a);
        let b = who(&there, "https://cloud", "s1", "other@x.io", true);
        assert_ne!(a, b, "each workspace keeps its own id");
        let global = global_id(&here, &a).unwrap();
        assert!(global.as_deref().is_some_and(|g| g.starts_with("gpr_") && g.len() == 44), "{global:?}");
        assert_eq!(global_id(&there, &b).unwrap(), global);
        for (issuer, subject) in [("https://cloud", "s2"), ("https://else", "s1"), ("https://clouds", "1")] {
            let other = db();
            let p = who(&other, issuer, subject, "a@x.io", true);
            assert_ne!(global_id(&other, &p).unwrap(), global, "{issuer} {subject}");
        }
    }

    #[test]
    fn a_session_from_before_people_gets_its_person_once() {
        let c = db();
        c.execute_batch("INSERT INTO org_members VALUES ('m','a@x.io','A'); INSERT INTO org_invites (token) VALUES ('t1'), ('t2');").unwrap();
        let p = of_session(&c, "t1", "m", 1).unwrap();
        assert_eq!(of_session(&c, "t1", "m", 2).unwrap(), p);
        assert_eq!(of_session(&c, "t2", "m", 2).unwrap(), p, "their other device");
    }
}
