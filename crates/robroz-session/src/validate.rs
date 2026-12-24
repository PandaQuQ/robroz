use std::collections::{BTreeSet, HashMap, HashSet};

use crate::project::project;
use crate::types::{GlobalType, Label, Role, SessionError};

/// Validate a `GlobalType` for MPST well-formedness and return its sorted
/// participant set:
/// 1. No self-communication (`from != to`).
/// 2. Non-empty, single-initiator `Choice`.
/// 3. Distinct branch labels within each `Choice`.
/// 4. Closed and guarded recursion (every `Var` is bound and crosses at least
///    one `Send`/`Choice` before recurring).
/// 5. Global projectability (`project(g, role)` succeeds for every participant).
pub fn validate(g: &GlobalType) -> Result<Vec<Role>, SessionError> {
    let mut roles = BTreeSet::new();
    let mut bound: HashMap<String, bool> = HashMap::new();
    check_structure(g, &mut bound, &mut roles)?;

    let participants: Vec<Role> = roles.into_iter().collect();
    for role in &participants {
        let _ = project(g, role)?;
    }
    Ok(participants)
}

fn check_structure(
    g: &GlobalType,
    bound: &mut HashMap<String, bool>,
    roles: &mut BTreeSet<Role>,
) -> Result<(), SessionError> {
    match g {
        GlobalType::End => Ok(()),
        GlobalType::Var(var) => match bound.get(var) {
            None => Err(SessionError::UnboundRecVar { var: var.clone() }),
            Some(false) => Err(SessionError::UnguardedRecursion { var: var.clone() }),
            Some(true) => Ok(()),
        },
        GlobalType::Rec { var, body } => {
            let prev = bound.insert(var.clone(), false);
            let res = check_structure(body, bound, roles);
            match prev {
                Some(old) => {
                    bound.insert(var.clone(), old);
                }
                None => {
                    bound.remove(var);
                }
            }
            res
        }
        GlobalType::Send { from, to, next, .. } => {
            if from == to {
                return Err(SessionError::SelfCommunication { role: from.clone() });
            }
            roles.insert(from.clone());
            roles.insert(to.clone());
            let mut guarded: HashMap<String, bool> =
                bound.keys().map(|k| (k.clone(), true)).collect();
            check_structure(next, &mut guarded, roles)
        }
        GlobalType::Choice { from, to, branches } => {
            if from == to {
                return Err(SessionError::SelfCommunication { role: from.clone() });
            }
            if branches.is_empty() {
                return Err(SessionError::EmptyChoice {
                    from: from.clone(),
                    to: to.clone(),
                });
            }
            roles.insert(from.clone());
            roles.insert(to.clone());

            let mut seen: HashSet<&Label> = HashSet::with_capacity(branches.len());
            for branch in branches {
                if !seen.insert(&branch.label) {
                    return Err(SessionError::DuplicateLabel {
                        from: from.clone(),
                        to: to.clone(),
                        label: branch.label.clone(),
                    });
                }
            }

            for branch in branches {
                let mut guarded: HashMap<String, bool> =
                    bound.keys().map(|k| (k.clone(), true)).collect();
                check_structure(&branch.next, &mut guarded, roles)?;
            }
            Ok(())
        }
    }
}
