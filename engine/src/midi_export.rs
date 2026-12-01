use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::mem::MaybeUninit;
use std::path::{Path, PathBuf};

use midly::{Format, Header, MetaMessage, MidiMessage, Smf, Timing, TrackEvent, TrackEventKind};

use crate::{
    Pattern, CLOSED_HAT_ROW, CLOSED_HAT_SECONDS, DRUMS, KICK_SECONDS, NOTE_TRACKS, OPEN_HAT_ROW,
    OPEN_HAT_SECONDS, SNARE_SECONDS, STEPS,
};

//////////////////////////////////////////////////////////////////////////////
// Sequencer rows and note timing
//
// MIDI ticks divide the beat into 960 parts. Every row uses the same grid
// and ends at the bar line, even when its first or last steps are silent.
// Bass and lead notes fill one step, including the swing of that step.
//////////////////////////////////////////////////////////////////////////////
const TICKS_PER_BEAT: u16 = 960;
const TICKS_PER_STEP: u32 = TICKS_PER_BEAT as u32 / 4;
const LOOP_END: u32 = TICKS_PER_STEP * STEPS as u32;
const DRUM_CHANNEL: u8 = 9; // MIDI channel numbers start at zero in the file.

const DRUM_ROWS: [(&str, u8, f32); 4] = [
    ("kick.mid", 36, KICK_SECONDS),
    ("snare.mid", 38, SNARE_SECONDS),
    ("closed-hat.mid", 42, CLOSED_HAT_SECONDS),
    ("open-hat.mid", 46, OPEN_HAT_SECONDS),
];
const NOTE_ROWS: [&str; 2] = ["bass.mid", "lead.mid"];

fn clip(
    notes: [u8; STEPS],
    velocities: &[u8; STEPS],
    channel: u8,
    drum_ring_seconds: Option<f32>,
    chokes: Option<&[bool; STEPS]>,
    pattern: &Pattern,
) -> Option<Smf<'static>> {
    if notes == [0; STEPS] {
        return None;
    }

    let tempo = (60_000_000.0 / f64::from(pattern.bpm)).round() as u32;
    let swing = (TICKS_PER_STEP as f32 * pattern.swing_offset()).round() as u32;
    let start_tick = |step: usize| step as u32 * TICKS_PER_STEP + (step as u32 % 2) * swing;
    let drum_ring_ticks = drum_ring_seconds.map(|seconds| {
        (f64::from(seconds) * 1_000_000.0 * f64::from(TICKS_PER_BEAT) / f64::from(tempo)).round()
            as u32
    });
    let mut track = Vec::new();
    track.push(TrackEvent {
        delta: 0.into(),
        kind: TrackEventKind::Meta(MetaMessage::Tempo(tempo.into())),
    });

    let mut previous_end = 0;
    for (step, &key) in notes.iter().enumerate().filter(|&(_, &key)| key != 0) {
        let start = start_tick(step);
        let end = if let Some(length) = drum_ring_ticks {
            // A retrigger replaces the previous voice. A closed hat cuts off an
            // earlier open hat, but an open hat on that same step still starts.
            let cutoff = ((step + 1)..STEPS)
                .find(|&next| notes[next] != 0 || chokes.is_some_and(|row| row[next]))
                .map_or(LOOP_END, start_tick);
            (start + length).min(cutoff)
        } else {
            start_tick(step + 1)
        };

        track.push(TrackEvent {
            delta: (start - previous_end).into(),
            kind: TrackEventKind::Midi {
                channel: channel.into(),
                message: MidiMessage::NoteOn {
                    key: key.into(),
                    vel: velocities[step].into(),
                },
            },
        });
        track.push(TrackEvent {
            delta: (end - start).into(),
            kind: TrackEventKind::Midi {
                channel: channel.into(),
                message: MidiMessage::NoteOff {
                    key: key.into(),
                    vel: 0.into(),
                },
            },
        });
        previous_end = end;
    }

    // REAPER can trim trailing silence when EndOfTrack is the only event at
    // the bar line. Empty text keeps the clip length without sounding a note.
    track.push(TrackEvent {
        delta: (LOOP_END - previous_end).into(),
        kind: TrackEventKind::Meta(MetaMessage::Text(b"")),
    });
    track.push(TrackEvent {
        delta: 0.into(),
        kind: TrackEventKind::Meta(MetaMessage::EndOfTrack),
    });
    let header = Header::new(Format::SingleTrack, Timing::Metrical(TICKS_PER_BEAT.into()));
    Some(Smf {
        header,
        tracks: vec![track],
    })
}

//////////////////////////////////////////////////////////////////////////////
// Export folders and file writes
//
// Each request reserves its own folder before writing. The engine returns
// that path only after every row is written and removes it on a write error.
//////////////////////////////////////////////////////////////////////////////
pub(super) fn export(pattern: &Pattern, destination: &Path) -> Result<PathBuf, String> {
    let mut files = Vec::new();
    for (row, (name, key, lifetime)) in DRUM_ROWS.into_iter().enumerate() {
        let notes = pattern.drums[row].map(|on| if on { key } else { 0 });
        let chokes = (row == OPEN_HAT_ROW).then_some(&pattern.drums[CLOSED_HAT_ROW]);
        if let Some(midi) = clip(
            notes,
            &pattern.velocities[row],
            DRUM_CHANNEL,
            Some(lifetime),
            chokes,
            pattern,
        ) {
            files.push((name, midi));
        }
    }
    for (row, name) in NOTE_ROWS.into_iter().enumerate() {
        let mut notes = [0; STEPS];
        for (step, key) in pattern.notes[row]
            .into_iter()
            .enumerate()
            .filter(|&(_, key)| key != 0)
        {
            let pitch = u16::from(key) + u16::from(pattern.transpose);
            if pitch > 127 {
                return Err(format!(
                    "Cannot export {} step {}: pitch {pitch} exceeds MIDI's limit of 127",
                    NOTE_TRACKS[row],
                    step + 1
                ));
            }
            notes[step] = pitch as u8;
        }
        if let Some(midi) = clip(
            notes,
            &pattern.velocities[DRUMS.len() + row],
            0,
            None,
            None,
            pattern,
        ) {
            files.push((name, midi));
        }
    }
    if files.is_empty() {
        return Err("No notes to export".into());
    }

    let folder = local_export_timestamp()
        .and_then(|timestamp| reserve_folder(destination, &timestamp))
        .map_err(|err| format!("MIDI export failed: {err}"))?;
    write_batch(&folder, &files)?;
    Ok(folder)
}

fn local_export_timestamp() -> io::Result<String> {
    // SAFETY: time accepts a null pointer when only its return value is needed.
    let seconds = unsafe { libc::time(std::ptr::null_mut()) };
    if seconds == -1 {
        return Err(io::Error::last_os_error());
    }

    let mut local = MaybeUninit::<libc::tm>::uninit();
    // SAFETY: localtime_r reads seconds and initializes local on success.
    let local = unsafe {
        if libc::localtime_r(&seconds, local.as_mut_ptr()).is_null() {
            return Err(io::Error::last_os_error());
        }
        local.assume_init()
    };

    // Match the local YYYYMMDD-HHMMSS timestamp in the panel's WAV filenames.
    Ok(format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        local.tm_year + 1900,
        local.tm_mon + 1,
        local.tm_mday,
        local.tm_hour,
        local.tm_min,
        local.tm_sec,
    ))
}

fn reserve_folder(destination: &Path, timestamp: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(destination)?;
    let mut suffix = 0u64;
    loop {
        let name = if suffix == 0 {
            format!("midi-{timestamp}")
        } else {
            format!("midi-{timestamp}-{suffix}")
        };
        let folder = destination.join(name);
        match fs::create_dir(&folder) {
            Ok(()) => return Ok(folder),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => suffix += 1,
            Err(err) => return Err(err),
        }
    }
}

fn write_batch(folder: &Path, files: &[(&str, Smf<'_>)]) -> Result<(), String> {
    for (name, midi) in files {
        let path = folder.join(name);
        let result = File::create_new(&path).and_then(|mut file| midi.write_std(&mut file));
        if let Err(err) = result {
            let message = format!("MIDI export failed writing {}: {err}", path.display());
            return match fs::remove_dir_all(folder) {
                Ok(()) => Err(message),
                Err(cleanup) => Err(format!(
                    "{message}. Could not remove partial export: {cleanup}"
                )),
            };
        }
    }
    Ok(())
}

//////////////////////////////////////////////////////////////////////////////
// Export verification
//
// Parse the files on disk to check how a MIDI reader sees their notes and
// loop boundaries. File-system checks cover omitted rows and failed batches.
//////////////////////////////////////////////////////////////////////////////
#[cfg(test)]
mod tests {
    use super::*;

    struct TestFolder(PathBuf);

    impl TestFolder {
        fn new() -> Self {
            Self(reserve_folder(&std::env::temp_dir(), &local_export_timestamp().unwrap()).unwrap())
        }
    }

    impl Drop for TestFolder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn check_clip(path: &Path, expected_channel: u8, expected_notes: &[(u8, u8, u32, u32)]) {
        let bytes = fs::read(path).unwrap();
        let midi = Smf::parse(&bytes).unwrap();
        assert_eq!(midi.header.format, Format::SingleTrack);
        assert_eq!(midi.header.timing, Timing::Metrical(960.into()));
        assert_eq!(midi.tracks.len(), 1);
        let track = &midi.tracks[0];
        assert_eq!(track.len(), 3 + 2 * expected_notes.len());
        assert_eq!(track[0].delta.as_int(), 0);
        assert_eq!(
            track[0].kind,
            TrackEventKind::Meta(MetaMessage::Tempo(500_000.into()))
        );
        let mut tick = 0;
        for (index, &(key, velocity, start, end)) in expected_notes.iter().enumerate() {
            let events = &track[1 + 2 * index..];
            tick += events[0].delta.as_int();
            assert_eq!(tick, start, "{path:?}");
            assert_eq!(
                events[0].kind,
                TrackEventKind::Midi {
                    channel: expected_channel.into(),
                    message: MidiMessage::NoteOn {
                        key: key.into(),
                        vel: velocity.into()
                    },
                },
            );
            tick += events[1].delta.as_int();
            assert_eq!(tick, end, "{path:?}");
            assert_eq!(
                events[1].kind,
                TrackEventKind::Midi {
                    channel: expected_channel.into(),
                    message: MidiMessage::NoteOff {
                        key: key.into(),
                        vel: 0.into()
                    },
                },
            );
        }
        let clip_end = &track[track.len() - 2];
        assert_eq!(clip_end.kind, TrackEventKind::Meta(MetaMessage::Text(b"")));
        assert_eq!(tick + clip_end.delta.as_int(), 3840);
        let last = track.last().unwrap();
        assert_eq!(last.kind, TrackEventKind::Meta(MetaMessage::EndOfTrack));
        assert_eq!(last.delta.as_int(), 0);
    }

    #[test]
    fn exports_six_aligned_clips_with_playback_timing_and_velocity() {
        let destination = TestFolder::new();
        let mut pattern = Pattern::blank("test", 120.0);
        pattern.swing = 0.5;
        pattern.transpose = 5;
        for (row, steps) in [vec![0, 15], vec![4], vec![2, 3, 5], vec![1, 3]]
            .into_iter()
            .enumerate()
        {
            for step in steps {
                pattern.drums[row][step] = true;
            }
        }
        pattern.notes[0][1] = 36;
        pattern.notes[0][2] = 36;
        pattern.notes[1][1] = 68;
        pattern.notes[1][15] = 91;
        pattern.velocities[0][15] = 1;
        pattern.velocities[4][1] = 64;

        let folder = export(&pattern, &destination.0).unwrap();
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 6);
        check_clip(
            &folder.join("kick.mid"),
            9,
            &[(36, 127, 0, 1344), (36, 1, 3660, 3840)],
        );
        check_clip(&folder.join("snare.mid"), 9, &[(38, 127, 960, 1536)]);
        check_clip(
            &folder.join("closed-hat.mid"),
            9,
            &[
                (42, 127, 480, 710),
                (42, 127, 780, 1010),
                (42, 127, 1260, 1490),
            ],
        );
        check_clip(
            &folder.join("open-hat.mid"),
            9,
            &[(46, 127, 300, 480), (46, 127, 780, 1260)],
        );
        check_clip(
            &folder.join("bass.mid"),
            0,
            &[(41, 64, 300, 480), (41, 127, 480, 780)],
        );
        check_clip(
            &folder.join("lead.mid"),
            0,
            &[(73, 127, 300, 480), (96, 127, 3660, 3840)],
        );
    }

    #[test]
    fn refuses_unrepresentable_pitches_before_creating_files() {
        let destination = TestFolder::new();
        let mut pattern = Pattern::blank("test", 120.0);
        pattern.drums[0][0] = true;
        pattern.notes[1][15] = 127;
        pattern.transpose = 11;

        assert_eq!(
            export(&pattern, &destination.0).unwrap_err(),
            "Cannot export lead step 16: pitch 138 exceeds MIDI's limit of 127"
        );
        assert_eq!(fs::read_dir(&destination.0).unwrap().count(), 0);
    }

    #[test]
    fn skips_empty_rows_and_gives_rapid_exports_separate_folders() {
        let destination = TestFolder::new();
        let mut pattern = Pattern::blank("test", 120.0);
        assert_eq!(
            export(&pattern, &destination.0).unwrap_err(),
            "No notes to export"
        );
        assert_eq!(fs::read_dir(&destination.0).unwrap().count(), 0);

        pattern.drums[0][0] = true;
        let first = export(&pattern, &destination.0).unwrap();
        let second = export(&pattern, &destination.0).unwrap();
        assert_ne!(first, second);
        for folder in [first, second] {
            assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
            check_clip(&folder.join("kick.mid"), 9, &[(36, 127, 0, 1344)]);
        }

        let same_timestamp = "20000102-030405";
        let first = reserve_folder(&destination.0, same_timestamp).unwrap();
        let second = reserve_folder(&destination.0, same_timestamp).unwrap();
        assert_eq!(first, destination.0.join("midi-20000102-030405"));
        assert_eq!(second, destination.0.join("midi-20000102-030405-1"));
    }

    #[test]
    fn write_failure_removes_the_partial_batch() {
        let destination = TestFolder::new();
        let mut pattern = Pattern::blank("test", 120.0);
        pattern.drums[0][0] = true;
        let earlier_export = export(&pattern, &destination.0).unwrap();
        let folder = reserve_folder(&destination.0, "20000102-030405").unwrap();
        let notes = pattern.drums[0].map(|on| if on { 36 } else { 0 });
        let first = clip(
            notes,
            &pattern.velocities[0],
            DRUM_CHANNEL,
            Some(KICK_SECONDS),
            None,
            &pattern,
        )
        .unwrap();
        let second = first.clone();
        fs::create_dir(folder.join("snare.mid")).unwrap();

        let error =
            write_batch(&folder, &[("kick.mid", first), ("snare.mid", second)]).unwrap_err();
        assert!(error.contains("snare.mid"), "{error}");
        assert!(!folder.exists());
        assert!(earlier_export.join("kick.mid").exists());
    }
}
