use std::ffi::OsString;

use kaijutsu_launcher::{Action, HelpTopic, KjMode, ParseError, parse};

fn args(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

#[test]
fn no_arguments_is_the_default_welcome_view() {
    assert_eq!(parse(Vec::<OsString>::new()), Ok(Action::Welcome));
}

#[test]
fn commands_map_to_distinct_actions() {
    let cases = [
        (vec!["welcome"], Action::Welcome),
        (vec!["connect"], Action::Connect),
        (vec!["serve"], Action::Serve),
        (vec!["setup"], Action::Setup),
        (vec!["doctor"], Action::Doctor),
        (vec!["--version"], Action::Version),
        (vec!["-V"], Action::Version),
        (vec!["--help"], Action::Help(HelpTopic::General)),
        (vec!["help"], Action::Help(HelpTopic::General)),
        (vec!["help", "connect"], Action::Help(HelpTopic::Connect)),
    ];
    for (argv, expected) in cases {
        assert_eq!(parse(args(&argv)), Ok(expected), "argv {argv:?}");
    }
}

#[test]
fn every_command_has_its_own_help() {
    let cases = [
        (vec!["welcome", "--help"], HelpTopic::Welcome),
        (vec!["connect", "--help"], HelpTopic::Connect),
        (vec!["serve", "--help"], HelpTopic::Serve),
        (vec!["kj", "--help"], HelpTopic::Kj),
        (vec!["kj", "--offline", "--help"], HelpTopic::Kj),
        (vec!["setup", "--help"], HelpTopic::Setup),
        (vec!["doctor", "--help"], HelpTopic::Doctor),
    ];
    for (argv, topic) in cases {
        assert_eq!(parse(args(&argv)), Ok(Action::Help(topic)), "argv {argv:?}");
    }
}

#[test]
fn kj_requires_an_explicit_mode() {
    for argv in [
        vec!["kj"],
        vec!["kj", "context", "list"],
        vec!["kj", "sh", "echo", "pwned"],
        vec!["kj", "--json", "context", "list"],
    ] {
        assert_eq!(parse(args(&argv)), Err(ParseError::KjModeRequired), "argv {argv:?}");
    }
}

#[test]
fn kj_modes_are_explicit_and_conflict() {
    assert_eq!(
        parse(args(&["kj", "--live", "--offline", "whoami"])),
        Err(ParseError::KjModeConflict)
    );
    assert_eq!(
        parse(args(&["kj", "--offline", "--live", "--", "whoami"])),
        Err(ParseError::KjModeConflict)
    );
    assert_eq!(
        parse(args(&["kj", "--live", "--live", "whoami"])),
        Err(ParseError::KjModeConflict)
    );
    assert_eq!(
        parse(args(&["kj", "--offline", "--offline", "--", "whoami"])),
        Err(ParseError::KjModeConflict)
    );
}

#[test]
fn kj_refuses_an_empty_verb() {
    for argv in [
        vec!["kj", "--live", ""],
        vec!["kj", "--offline", "--", ""],
    ] {
        assert_eq!(parse(args(&argv)), Err(ParseError::KjVerbRequired), "argv {argv:?}");
    }
}

#[test]
fn kj_preserves_literal_arguments_after_the_verb() {
    assert_eq!(
        parse(args(&["kj", "--live", "whoami", "--live", "--offline", "--", "x"])),
        Ok(Action::Kj(
            KjMode::Live,
            args(&["whoami", "--live", "--offline", "--", "x"])
        ))
    );
    assert_eq!(
        parse(args(&["kj", "--live", "--", "--offline"])),
        Ok(Action::Kj(KjMode::Live, args(&["--offline"])))
    );
}

#[test]
fn kj_requires_a_verb_after_the_mode() {
    for argv in [
        vec!["kj", "--live"],
        vec!["kj", "--offline"],
        vec!["kj", "--live", "--"],
        vec!["kj", "--offline", "--"],
    ] {
        assert_eq!(parse(args(&argv)), Err(ParseError::KjVerbRequired), "argv {argv:?}");
    }
}

#[test]
fn kj_modes_are_distinct_and_carry_the_verb_verbatim() {
    assert_eq!(
        parse(args(&["kj", "--live", "whoami"])),
        Ok(Action::Kj(KjMode::Live, args(&["whoami"])))
    );
    assert_eq!(
        parse(args(&["kj", "--offline", "--", "block", "read", "abc#1"])),
        Ok(Action::Kj(
            KjMode::Offline,
            args(&["block", "read", "abc#1"])
        ))
    );
    assert_eq!(
        parse(args(&["kj", "--live", "some", "verb", "--offline"])),
        Ok(Action::Kj(
            KjMode::Live,
            args(&["some", "verb", "--offline"])
        ))
    );
}

#[test]
fn live_kj_sh_token_stays_a_kj_verb() {
    assert_eq!(
        parse(args(&["kj", "--live", "sh", "echo", "pwned"])),
        Ok(Action::Kj(
            KjMode::Live,
            args(&["sh", "echo", "pwned"])
        ))
    );
}

#[test]
fn serve_refuses_admin_and_forwarded_arguments() {
    for argv in [
        vec!["serve", "init"],
        vec!["serve", "bootstrap"],
        vec!["serve", "kj", "--", "whoami"],
        vec!["serve", "rc", "reseed"],
        vec!["serve", "--port", "2223"],
    ] {
        assert_eq!(
            parse(args(&argv)),
            Err(ParseError::UnexpectedArguments { command: Some("serve") }),
            "argv {argv:?}"
        );
    }
}

#[test]
fn no_arg_commands_refuse_forwarded_arguments() {
    for (argv, command) in [
        (vec!["connect", "--host", "zorak"], "connect"),
        (vec!["welcome", "--profile", "work"], "welcome"),
        (vec!["setup", "--root", "amy"], "setup"),
        (vec!["doctor", "--json"], "doctor"),
    ] {
        assert_eq!(
            parse(args(&argv)),
            Err(ParseError::UnexpectedArguments { command: Some(command) }),
            "argv {argv:?}"
        );
    }
}

#[test]
fn unknown_and_shell_looking_input_is_refused() {
    for argv in [
        vec!["ls"],
        vec!["echo", "pwned"],
        vec!["sh", "-c", "touch /tmp/kaijutsu-launcher-pwned"],
        vec![";", "touch", "/tmp/kaijutsu-launcher-pwned"],
        vec!["tui"],
        vec!["init"],
        vec!["kj-init"],
    ] {
        assert_eq!(parse(args(&argv)), Err(ParseError::UnknownCommand), "argv {argv:?}");
    }
    for argv in [vec!["--shell"], vec!["-c", "echo pwned"], vec!["--port", "2223"]] {
        assert_eq!(parse(args(&argv)), Err(ParseError::UnknownOption), "argv {argv:?}");
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_input_is_refused_without_lossy_guessing() {
    use std::os::unix::ffi::OsStringExt;

    let bad = OsString::from_vec(vec![b'k', b'j', 0xff]);
    assert_eq!(parse([bad]), Err(ParseError::UnknownCommand));
}

#[test]
fn errors_never_echo_input_tokens() {
    let secret = "secret-token-123";
    let error = parse(args(&[secret, "argument"])).expect_err("unknown command");
    assert!(!error.to_string().contains(secret));
    let error = parse(args(&["serve", secret])).expect_err("forwarded argument");
    assert!(!error.to_string().contains(secret));
    let error = parse(args(&["help", secret])).expect_err("unknown help topic");
    assert!(!error.to_string().contains(secret));
}
