// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;

use xenora_profile::{
    GamertagComponent, LocalUserDirectory, LocalUserFixture, MAX_USER_HANDLES, Privilege,
    ProfileError,
};

fn fixture(key: &str, modern: &str, suffix: Option<&str>) -> LocalUserFixture {
    LocalUserFixture {
        fixture_key: key.to_owned(),
        modern_gamertag: modern.to_owned(),
        modern_suffix: suffix.map(str::to_owned),
        classic_gamertag: format!("{modern}Classic"),
        locale: "en-US".to_owned(),
        region: "US".to_owned(),
    }
}

#[test]
fn default_fixture_is_deterministic_and_local_only() {
    let directory = LocalUserDirectory::with_default_fixture();
    assert_eq!(directory.local_user_ids().unwrap(), [1]);
    let user = directory.user_handle(1).unwrap();
    assert_eq!(user.local_id().unwrap(), 1);
    assert_eq!(user.fixture_key().unwrap(), "local-fixture-user");
    assert_eq!(user.locale().unwrap(), "en-US");
    assert_eq!(user.region().unwrap(), "US");
    assert_eq!(
        user.gamertag_string(GamertagComponent::Modern).unwrap(),
        "XenoraLocal"
    );
    assert_eq!(
        user.gamertag_string(GamertagComponent::UniqueModern)
            .unwrap(),
        "XenoraLocal"
    );
    assert_eq!(
        user.gamertag_string(GamertagComponent::Classic).unwrap(),
        "XenoraLocal"
    );
    assert!(matches!(
        directory.authenticate_with_xbox_live(),
        Err(ProfileError::Unsupported(_))
    ));
}

#[test]
fn gamertag_components_and_exact_buffer_contract() {
    let directory =
        LocalUserDirectory::new(vec![fixture("player", "Dragon", Some("1652"))]).unwrap();
    let user = directory.user_handle(1).unwrap();
    assert_eq!(
        user.gamertag_string(GamertagComponent::Modern).unwrap(),
        "Dragon"
    );
    assert_eq!(
        user.gamertag_string(GamertagComponent::ModernSuffix)
            .unwrap(),
        "1652"
    );
    assert_eq!(
        user.gamertag_string(GamertagComponent::UniqueModern)
            .unwrap(),
        "Dragon#1652"
    );
    assert_eq!(
        user.gamertag_string(GamertagComponent::Classic).unwrap(),
        "DragonClassic"
    );

    let required = user
        .gamertag_required_bytes(GamertagComponent::UniqueModern)
        .unwrap();
    assert_eq!(required, "Dragon#1652".len());
    let mut exact = vec![0u8; required];
    assert_eq!(
        user.copy_gamertag_utf8(GamertagComponent::UniqueModern, &mut exact)
            .unwrap(),
        required
    );
    assert_eq!(exact, b"Dragon#1652");

    let mut short = vec![b'x'; required - 1];
    assert_eq!(
        user.copy_gamertag_utf8(GamertagComponent::UniqueModern, &mut short),
        Err(ProfileError::InsufficientBuffer {
            required,
            capacity: required - 1,
        })
    );
    assert_eq!(short, vec![b'x'; required - 1]);
}

#[test]
fn invalid_fixture_data_is_rejected() {
    assert!(matches!(
        LocalUserDirectory::new(vec![]),
        Err(ProfileError::InvalidFixture(_))
    ));
    for mutate in [
        (|user: &mut LocalUserFixture| user.fixture_key.clear()) as fn(&mut LocalUserFixture),
        (|user| user.fixture_key.push_str("bad/key")) as fn(&mut LocalUserFixture),
        (|user| user.modern_gamertag.clear()) as fn(&mut LocalUserFixture),
        (|user| user.modern_gamertag.push('\n')) as fn(&mut LocalUserFixture),
        (|user| user.modern_suffix = Some(String::new())) as fn(&mut LocalUserFixture),
        (|user| user.modern_suffix = Some("12a".to_owned())) as fn(&mut LocalUserFixture),
        (|user| user.locale = "en_US".to_owned()) as fn(&mut LocalUserFixture),
        (|user| user.region = "usa".to_owned()) as fn(&mut LocalUserFixture),
    ] {
        let mut user = fixture("player", "Dragon", Some("1652"));
        mutate(&mut user);
        assert!(matches!(
            LocalUserDirectory::new(vec![user]),
            Err(ProfileError::InvalidFixture(_))
        ));
    }
    let duplicate = fixture("player", "Other", None);
    assert!(matches!(
        LocalUserDirectory::new(vec![fixture("player", "Dragon", None), duplicate]),
        Err(ProfileError::InvalidFixture(_))
    ));
}

#[test]
fn duplicated_handles_compare_and_expire_independently() {
    let directory = LocalUserDirectory::new(vec![
        fixture("one", "One", None),
        fixture("two", "Two", None),
    ])
    .unwrap();
    assert_eq!(directory.local_user_ids().unwrap(), [1, 2]);
    let one = directory.user_handle(1).unwrap();
    let duplicate = one.duplicate().unwrap();
    let two = directory.user_handle(2).unwrap();
    assert!(one.same_user(&duplicate).unwrap());
    assert!(!one.same_user(&two).unwrap());
    assert_eq!(duplicate.local_id().unwrap(), 1);

    one.close();
    one.close();
    assert_eq!(one.local_id().unwrap_err(), ProfileError::HandleExpired);
    assert_eq!(duplicate.local_id().unwrap(), 1);
    assert_eq!(
        one.same_user(&duplicate).unwrap_err(),
        ProfileError::HandleExpired
    );
}

#[test]
fn directory_close_expires_every_handle() {
    let directory = LocalUserDirectory::with_default_fixture();
    let user = directory.user_handle(1).unwrap();
    directory.close();
    assert_eq!(user.local_id().unwrap_err(), ProfileError::HandleExpired);
    assert_eq!(
        directory.local_user_ids().unwrap_err(),
        ProfileError::HandleExpired
    );
}

#[test]
fn network_ui_tokens_and_privileges_fail_explicitly() {
    let directory = LocalUserDirectory::with_default_fixture();
    let user = directory.user_handle(1).unwrap();
    for result in [
        user.check_privilege(Privilege::XboxLiveAuthentication),
        user.check_privilege(Privilege::Multiplayer),
        user.check_privilege(Privilege::Communications),
        user.check_privilege(Privilege::UserGeneratedContent),
        user.xbox_live_token().map(|_| ()),
        user.resolve_issue_with_ui(),
        directory.add_user_with_ui().map(|_| ()),
    ] {
        assert!(matches!(result, Err(ProfileError::Unsupported(_))));
    }
}

#[test]
fn handle_table_is_bounded_and_reused_after_close() {
    let directory = LocalUserDirectory::with_default_fixture();
    let first = directory.user_handle(1).unwrap();
    let mut handles = Vec::new();
    for _ in 1..MAX_USER_HANDLES {
        handles.push(first.duplicate().unwrap());
    }
    assert_eq!(
        first.duplicate().err().unwrap(),
        ProfileError::TooManyHandles
    );
    drop(handles);
    assert!(first.duplicate().is_ok());
}

#[test]
fn concurrent_duplication_and_queries_are_race_free() {
    let directory = Arc::new(LocalUserDirectory::with_default_fixture());
    let user = Arc::new(directory.user_handle(1).unwrap());
    let mut threads = Vec::new();
    for _ in 0..4 {
        let user = Arc::clone(&user);
        threads.push(std::thread::spawn(move || {
            for _ in 0..20 {
                let duplicate = user.duplicate().unwrap();
                assert_eq!(duplicate.local_id().unwrap(), 1);
                assert!(duplicate.same_user(&user).unwrap());
                assert_eq!(duplicate.locale().unwrap(), "en-US");
            }
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
}

#[test]
fn ten_thousand_handle_churn_cycles_leave_table_reusable() {
    let directory = LocalUserDirectory::with_default_fixture();
    let user = directory.user_handle(1).unwrap();
    for _ in 0..10_000 {
        drop(user.duplicate().unwrap());
    }
    assert!(user.duplicate().is_ok());
}
