//! Exercise the real queue, epoch check, hand-off lock, wake and join
//! under deterministic scheduling. All frames are due immediately, so
//! no schedule depends on the wall clock or a timed condition wait.
use super::*;
use loom::sync::mpsc;
use media::{PixelFormat, Plane};

struct Recorder {
    seen: Mutex<Vec<u64>>,
    delivered: mpsc::Sender<()>,
}

impl Output for Arc<Recorder> {
    fn video(&self, _: &FrameRef<'_>, stamp: u64, _: &ColorInfo, _: Transfer) {
        lock(&self.seen).push(stamp);
        if stamp == 2 {
            self.delivered.send(()).unwrap();
        }
    }

    fn clear(&self) {
        lock(&self.seen).push(0);
    }

    fn ticks(&self) -> Option<(u64, u64)> {
        None
    }

    fn now(&self) -> u64 {
        10
    }
}

fn push(pacer: &Pacer, stamp: u64) {
    let frame = FrameRef::new(
        PixelFormat::Y800,
        1,
        1,
        &[Plane {
            data: &[1],
            linesize: 1,
        }],
    )
    .unwrap();
    let color = ColorInfo {
        matrix: [0.0; 16],
        range_min: [0.0; 3],
        range_max: [1.0; 3],
        full_range: true,
    };
    pacer.video(&frame, stamp, &color, Transfer::Sdr);
}

#[test]
fn clear_cancels_in_flight_frames_and_the_replacement_wakes_the_worker() {
    loom::model(|| {
        let (delivered, rx) = mpsc::channel();
        let recorder = Arc::new(Recorder {
            seen: Mutex::new(vec![]),
            delivered,
        });
        let pacer = Pacer::new(recorder.clone());
        push(&pacer, 1);
        pacer.clear();
        push(&pacer, 2);
        rx.recv().unwrap();
        pacer.stop();
        assert!(matches!(
            lock(&recorder.seen).as_slice(),
            [0, 2] | [1, 0, 2]
        ));
        assert_eq!(pacer.playback().depth, 0);
    });
}

#[test]
fn stop_racing_a_producer_joins_the_worker_and_rejects_later_frames() {
    loom::model(|| {
        let (delivered, _rx) = mpsc::channel();
        let recorder = Arc::new(Recorder {
            seen: Mutex::new(vec![]),
            delivered,
        });
        let pacer = Arc::new(Pacer::new(recorder.clone()));
        let producer = pacer.clone();
        let pushing = loom::thread::spawn(move || push(&producer, 1));
        pacer.stop();
        let seen = lock(&recorder.seen).clone();
        pushing.join().unwrap();
        let queued = pacer.playback().queued;
        push(&pacer, 3);
        assert_eq!(queued, pacer.playback().queued);
        assert!(matches!(seen.as_slice(), [] | [1]));
        assert_eq!(seen, *lock(&recorder.seen));
    });
}
