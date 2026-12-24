use std::collections::BTreeMap;

use crate::types::{GlobalType, Label, LocalBranch, LocalType, PayloadSort, Role, SessionError};

/// Returns true if `role` appears as a sender or receiver anywhere inside `g`.
pub(crate) fn role_in_global(g: &GlobalType, role: &Role) -> bool {
    match g {
        GlobalType::Send { from, to, next, .. } => {
            from == role || to == role || role_in_global(next, role)
        }
        GlobalType::Choice { from, to, branches } => {
            from == role || to == role || branches.iter().any(|b| role_in_global(&b.next, role))
        }
        GlobalType::Rec { body, .. } => role_in_global(body, role),
        GlobalType::Var(_) | GlobalType::End => false,
    }
}

/// Project a `GlobalType` onto a single participant `role`, applying
/// external-choice merging (`[mrg-id]`, `[mrg-bra]`, `[mrg-rec]`) when `role`
/// is not directly involved in a `Choice`.
pub fn project(g: &GlobalType, role: &Role) -> Result<LocalType, SessionError> {
    match g {
        GlobalType::End => Ok(LocalType::End),
        GlobalType::Var(v) => Ok(LocalType::Var(v.clone())),
        GlobalType::Rec { var, body } => {
            if !role_in_global(body, role) {
                return Ok(LocalType::End);
            }
            let projected = project(body, role)?;
            match projected {
                LocalType::End => Ok(LocalType::End),
                LocalType::Var(ref v) if v == var => Ok(LocalType::End),
                other => Ok(LocalType::Rec {
                    var: var.clone(),
                    body: Box::new(other),
                }),
            }
        }
        GlobalType::Send {
            from,
            to,
            label,
            payload,
            next,
        } => {
            let cont = project(next, role)?;
            if role == from {
                Ok(LocalType::Select {
                    to: to.clone(),
                    branches: vec![LocalBranch {
                        label: label.clone(),
                        payload: *payload,
                        next: cont,
                    }],
                })
            } else if role == to {
                Ok(LocalType::Branch {
                    from: from.clone(),
                    branches: vec![LocalBranch {
                        label: label.clone(),
                        payload: *payload,
                        next: cont,
                    }],
                })
            } else {
                Ok(cont)
            }
        }
        GlobalType::Choice { from, to, branches } => {
            if branches.is_empty() {
                return Err(SessionError::EmptyChoice {
                    from: from.clone(),
                    to: to.clone(),
                });
            }
            if role == from {
                let mut local_branches = Vec::with_capacity(branches.len());
                for b in branches {
                    local_branches.push(LocalBranch {
                        label: b.label.clone(),
                        payload: b.payload,
                        next: project(&b.next, role)?,
                    });
                }
                Ok(LocalType::Select {
                    to: to.clone(),
                    branches: local_branches,
                })
            } else if role == to {
                let mut local_branches = Vec::with_capacity(branches.len());
                for b in branches {
                    local_branches.push(LocalBranch {
                        label: b.label.clone(),
                        payload: b.payload,
                        next: project(&b.next, role)?,
                    });
                }
                Ok(LocalType::Branch {
                    from: from.clone(),
                    branches: local_branches,
                })
            } else {
                let mut iter = branches.iter();
                let first = iter.next().expect("non-empty choice checked above");
                let mut acc = project(&first.next, role)?;
                for b in iter {
                    let next_proj = project(&b.next, role)?;
                    acc = merge_local(role, acc, next_proj)?;
                }
                Ok(acc)
            }
        }
    }
}

/// Merge two projected local types for an uninvolved participant `role`:
/// - `[mrg-id]`: identical types merge to themselves.
/// - `[mrg-bra]`: external choices (`Branch`) from the same sender merge by
///   taking the union of disjoint labels and recursively merging shared labels
///   with identical payload sorts.
/// - `[mrg-rec]`: recursive types with the same binder merge their bodies.
pub fn merge_local(role: &Role, t1: LocalType, t2: LocalType) -> Result<LocalType, SessionError> {
    if t1 == t2 {
        return Ok(t1);
    }

    match (t1, t2) {
        (
            LocalType::Branch {
                from: from1,
                branches: branches1,
            },
            LocalType::Branch {
                from: from2,
                branches: branches2,
            },
        ) => {
            if from1 != from2 {
                return Err(SessionError::MergeConflict {
                    role: role.clone(),
                    detail: format!(
                        "cannot merge branches from different senders `{from1}` and `{from2}`"
                    ),
                });
            }
            let mut merged: BTreeMap<Label, (PayloadSort, LocalType)> = BTreeMap::new();
            for b in branches1 {
                merged.insert(b.label, (b.payload, b.next));
            }
            for b in branches2 {
                if let Some((existing_payload, existing_next)) = merged.remove(&b.label) {
                    if existing_payload != b.payload {
                        return Err(SessionError::MergeConflict {
                            role: role.clone(),
                            detail: format!(
                                "conflicting payload sort on label `{}`: `{existing_payload:?}` vs `{:?}`",
                                b.label, b.payload
                            ),
                        });
                    }
                    let combined = merge_local(role, existing_next, b.next)?;
                    merged.insert(b.label, (existing_payload, combined));
                } else {
                    merged.insert(b.label, (b.payload, b.next));
                }
            }
            let branches = merged
                .into_iter()
                .map(|(label, (payload, next))| LocalBranch {
                    label,
                    payload,
                    next,
                })
                .collect();
            Ok(LocalType::Branch {
                from: from1,
                branches,
            })
        }
        (
            LocalType::Rec {
                var: v1,
                body: body1,
            },
            LocalType::Rec {
                var: v2,
                body: body2,
            },
        ) if v1 == v2 => {
            let body = merge_local(role, *body1, *body2)?;
            Ok(LocalType::Rec {
                var: v1,
                body: Box::new(body),
            })
        }
        (left, right) => Err(SessionError::MergeConflict {
            role: role.clone(),
            detail: format!("incompatible local types `{left:?}` and `{right:?}`"),
        }),
    }
}
