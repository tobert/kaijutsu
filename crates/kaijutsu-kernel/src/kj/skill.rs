use clap::{Parser, Subcommand};
use kaijutsu_types::ContentType;

use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult};
use crate::mcp::CallContext;

/// Discover and read Markdown guides from this kernel's /config/skills.
#[derive(Debug, Parser)]
#[command(name = "skill", no_binary_name = true)]
pub(crate) struct SkillArgs {
    #[command(subcommand)]
    command: SkillCommand,
}

#[derive(Debug, Subcommand)]
enum SkillCommand {
    /// List names, descriptions and URIs without guide bodies.
    List,
    /// Return one complete SKILL.md (up to 64 KiB). Reading grants no authority.
    Read {
        /// Exact name or URI from `kj skill list`.
        key: String,
    },
}

impl Classify for SkillArgs {
    fn effect(&self) -> Effect {
        Effect::Read
    }
}

impl KjDispatcher {
    pub(super) async fn dispatch_skill(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let args = match super::parse_args::<SkillArgs>("skill", argv) {
            Ok(args) => args,
            Err(answer) => return answer,
        };
        let ctx = CallContext::of(caller.inv.clone(), self.kernel().id());
        let result = match args.command {
            SkillCommand::List => self.kernel().list_skills(&ctx).await.map(|entries| {
                let text = entries.iter().map(|s| format!("{}\t{}\t{}", s.name, s.description, s.uri))
                    .collect::<Vec<_>>().join("\n");
                KjResult::ok_with_data(text, serde_json::json!(entries))
            }),
            SkillCommand::Read { key } => self.kernel().read_skill(&ctx, &key).await
                .map(|text| KjResult::ok_typed(text, ContentType::Markdown)),
        };
        result.unwrap_or_else(|e| KjResult::Err(format!("kj skill: {e:#}")))
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::{test_caller, test_dispatcher};
    use crate::vfs::backends::LocalBackend;

    #[tokio::test]
    async fn shipped_skills_are_discovered_on_fresh_seed_and_local_edits_survive_reseed() {
        use crate::seed_skills::{ensure_skills_seed_files, reseed_skills_files, seed_files};
        let root = tempfile::tempdir().unwrap();
        let d = test_dispatcher().await;
        let caller = test_caller();
        let rel = "handoff/SKILL.md";
        let file = root.path().join(rel);
        assert_eq!(ensure_skills_seed_files(root.path()).unwrap(), seed_files().len());
        d.kernel().mount("/config/skills", LocalBackend::new(root.path())).await;
        let list = d.dispatch(&["skill", "list"].map(String::from), &caller).await;
        assert!(list.is_ok(), "{}", list.message());
        let catalog = list.message();
        assert!(!catalog.contains("# Handoff"));
        let assets = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/defaults/skills");
        for name in ["config-update", "steward-tuning", "provider-pricing", "handoff", "review-by-counterexample", "tmux-wake", "supervise", "coder", "scout", "deployer", "reconcile-reports", "wait-or-yield", "house-band", "second-knock", "pass-eight"] {
            let uri = format!("kj://skills/{name}/SKILL.md");
            assert!(catalog.lines().any(|line| line.starts_with(&format!("{name}\t")) && line.ends_with(&uri)), "missing {name}: {catalog}");
            let expected = std::fs::read_to_string(assets.join(name).join("SKILL.md")).unwrap();
            assert_eq!(std::fs::read_to_string(root.path().join(name).join("SKILL.md")).unwrap(), expected);
            for key in [name, uri.as_str()] {
                let read = d.dispatch(&["skill", "read", key].map(String::from), &caller).await;
                assert!(read.is_ok(), "{key}: {}", read.message());
                assert_eq!(read.message(), expected, "{key}");
            }
        }
        let local = "---\nname: handoff\ndescription: Local procedure.\n---\n# Local notes\n";
        std::fs::write(&file, local).unwrap();
        let report = reseed_skills_files(root.path(), false).unwrap();
        assert_eq!(report.diverged, [rel]);
        assert_eq!((report.written, report.replaced), (0, 0));
        let read = d.dispatch(&["skill", "read", "handoff"].map(String::from), &caller).await;
        assert_eq!(read.message(), local);
    }

    fn jam_tunes(name: &str, per_score: usize, voices: usize, bars: usize) -> Vec<kaijutsu_abc::Tune> {
        use crate::seed_skills::seed_body;
        use kaijutsu_abc::engrave::{EngravingOptions, layout::lay_out};
        use kaijutsu_abc::{ParseMode, parse_with_mode};

        let guide = seed_body(&format!("/config/skills/{name}/SKILL.md"))
            .unwrap_or_else(|| panic!("missing shipped skill: {name}"));
        // Keep the examples in text fences so reading a guide does not open a score.
        let scores = guide.split("\n```text\n").skip(1).filter(|s| s.trim_start().starts_with("X:"));
        let mut tunes = Vec::new();
        for (index, block) in scores.enumerate() {
            let abc = block.split_once("\n```").expect("closing score fence").0;
            let label = format!("{name} score {}", index + 1);
            let parsed = parse_with_mode(abc, ParseMode::Strict);
            assert!(!parsed.has_errors(), "{label}: {:?}", parsed.feedback);
            assert_eq!(parsed.value.len(), per_score, "{label}: tunes");
            assert_eq!(super::super::audio::abc_to_midis(abc, &label).unwrap().len(), per_score);
            for tune in parsed.value {
                assert_eq!(tune.voices.len(), voices, "{label}: voices");
                let tempo = tune.header.tempo.as_ref().unwrap();
                assert_eq!((tempo.beat_unit, tempo.bpm, tempo.assumed), ((1, 4), 96, false), "{label}: tempo");
                let layout = lay_out(&tune, &EngravingOptions::default(), 800.0);
                assert_eq!(layout.bars.len(), bars, "{label}: bars");
                for bar in layout.bars {
                    assert!((bar.length - 4.0).abs() < 1e-6, "{label}: {bar:?}");
                }
                tunes.push(tune);
            }
        }
        tunes
    }

    fn note_on(event: &kaijutsu_abc::midi::MidiEvent) -> Option<(u32, u8, u8)> {
        match event.data.as_slice() {
            [status, key, 1..=127] if *status & 0xf0 == 0x90 => Some((event.tick, *status & 0x0f, *key)),
            _ => None,
        }
    }

    #[test]
    fn second_knock_moves_one_attack_between_parts() {
        use kaijutsu_abc::{MidiParams, Tune, midi::events};

        let takes = jam_tunes("second-knock", 1, 2, 8);
        assert_eq!(takes.len(), 2);
        let params = MidiParams::default();
        let beat_tick = |bar: u32, beat: u32| ((bar - 1) * 4 + beat - 1) * u32::from(params.ticks_per_beat);
        for (take, expected) in takes.iter().zip([(Some("1"), 69), (Some("2"), 57)]) {
            let mut onsets = Vec::new();
            for voice in &take.voices {
                let solo = Tune { header: take.header.clone(), voices: vec![voice.clone()] };
                for (tick, _, key) in events(&solo, &params).iter().filter_map(note_on) {
                    if tick == beat_tick(5, 3) {
                        onsets.push((voice.id.as_deref(), key));
                    }
                }
            }
            assert_eq!(onsets, [expected], "single A onset at bar 5 beat 3");
        }
    }

    #[test]
    fn pass_eight_starts_with_four_stick_clicks_alone() {
        use kaijutsu_abc::{MidiParams, midi::events};

        let backing = jam_tunes("pass-eight", 3, 1, 33);
        assert_eq!(backing.len(), 3);
        let params = MidiParams::default();
        let quarter = u32::from(params.ticks_per_beat);
        let mut parts = Vec::new();
        let mut count_in = Vec::new();
        for tune in &backing {
            let midi = events(tune, &params);
            let program = midi.iter().find_map(|event| match event.data.as_slice() {
                [status, program] if *status & 0xf0 == 0xc0 => Some(*program),
                _ => None,
            });
            let (_, channel, _) = midi.iter().find_map(note_on).expect("backing part has no MIDI notes");
            parts.push((program, channel == 9));
            count_in.extend(midi.iter().filter_map(note_on).filter(|(tick, _, _)| *tick < 4 * quarter));
        }
        parts.sort_unstable();
        assert_eq!(parts, [(None, true), (Some(4), false), (Some(32), false)]);
        assert_eq!(count_in, [0, 1, 2, 3].map(|beat| (beat * quarter, 9, 37)));
    }

    #[tokio::test]
    async fn skill_discovery_then_explicit_read() {
        let d = test_dispatcher().await;
        let caller = test_caller();
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("review");
        std::fs::create_dir(&dir).unwrap();
        let doc = "---\nname: review\ndescription: Check a claim.\n---\n# Body only\n";
        std::fs::write(dir.join("SKILL.md"), doc).unwrap();
        d.kernel().mount("/config/skills", LocalBackend::new(root.path())).await;
        let mut system = crate::mcp::CallContext::system();
        system.kernel_id = d.kernel().id();
        assert!(d.kernel().list_skills(&system).await.is_err());
        assert!(d.kernel().read_skill(&crate::mcp::CallContext::test(), "review").await.is_err());
        let list = d.dispatch(&["skill".into(), "list".into()], &caller).await;
        assert!(list.is_ok(), "{}", list.message());
        assert!(list.message().contains("Check a claim."));
        assert!(!list.message().contains("Body only"));
        for name in ["review", "kj://skills/review/SKILL.md"] {
            let read = d.dispatch(&["skill".into(), "read".into(), name.into()], &caller).await;
            assert_eq!(read.message(), doc);
        }
        let help = d.dispatch(&["skill".into(), "--help".into()], &caller).await;
        println!("{}", help.message());
        assert!(help.message().contains("list") && help.message().contains("read"));
    }
}
