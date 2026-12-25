use super::*;
use crate::invocation::Invocation;
use crate::kj::test_helpers::{register_context, test_dispatcher_persistent};
use kaijutsu_types::{PrincipalId, SessionId, TurnId};
use std::sync::Arc;

#[tokio::test]
async fn actor_control_requires_the_current_console_and_its_user_key() {
    let d = test_dispatcher_persistent().await;
    let (root, console) = d.kernel_db().lock().seed_test_root_console().unwrap();
    let worker = register_context(&d, Some("candidate"), None, root);
    d.kernel_db().lock().note_supervisor_intent(worker, Some(console)).unwrap();
    d.kernel_db().lock().assign_stand_in_character(worker, PrincipalId::new()).unwrap();
    let owner = KjCaller::new(Invocation::new(root, Some(console), SessionId::new()));
    let check = |c: &KjCaller| d.actor_console(&d.kernel_db().lock(), c, worker).is_ok();
    assert!(!check(&owner), "the principal alone does not prove a user session");
    d.kernel().register_session_user_key(owner.inv.session_id, Arc::new(|| true));
    assert!(check(&owner));
    for mutator in [
        (|c: &mut KjCaller| c.inv.actor_id = PrincipalId::new()) as fn(&mut KjCaller),
        |c| c.inv.principal_id = PrincipalId::new(),
        |c| c.inv.context_id = None,
        |c| c.inv.rc_depth = 1,
        |c| c.privileged = true,
        |c| c.inv.turn = Some(TurnId::new()),
    ] {
        let mut invalid = owner.clone();
        mutator(&mut invalid);
        assert!(!check(&invalid), "{invalid:?}");
    }
    let mut joined = owner.clone();
    joined.inv.context_id = Some(worker);
    assert!(!check(&joined));
    d.kernel().forget_session_user_key(owner.inv.session_id);
    assert!(!check(&owner));
}
