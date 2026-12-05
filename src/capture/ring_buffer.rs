use crate::config::{MAX_REPLAY_DURATION_SEC, MIN_REPLAY_DURATION_SEC};
use std::collections::VecDeque;

#[derive(Debug, Clone)]
pub struct EncodedVideoPacket {
    pub data: Vec<u8>,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
    pub is_keyframe: bool,
}

#[derive(Debug, Clone)]
pub struct EncodedAudioPacket {
    pub data: Vec<u8>,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, Default)]
pub struct ReplayStats {
    pub total_bytes: usize,
    pub span_sec: f64,
    pub video_packets: usize,
    pub audio_packets: usize,
}

#[derive(Debug, Clone)]
pub struct ReplaySnapshot {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub sps_pps: Vec<u8>,
    pub audio_asc: Option<Vec<u8>>,
    pub video_packets: Vec<EncodedVideoPacket>,
    pub audio_packets: Vec<EncodedAudioPacket>,
    pub duration_sec: f64,
}

/// Keyframe-aligned in-memory circular buffer storing compressed H.264 & AAC packets.
pub struct ReplayRingBuffer {
    target_duration_100ns: i64,
    video_packets: VecDeque<EncodedVideoPacket>,
    audio_packets: VecDeque<EncodedAudioPacket>,
    total_bytes: usize,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    sps_pps: Vec<u8>,
    audio_asc: Option<Vec<u8>>,
}

impl ReplayRingBuffer {
    pub fn new(duration_sec: u32) -> Self {
        let clamped = duration_sec.clamp(MIN_REPLAY_DURATION_SEC, MAX_REPLAY_DURATION_SEC);
        Self {
            target_duration_100ns: (clamped as i64) * 10_000_000,
            video_packets: VecDeque::new(),
            audio_packets: VecDeque::new(),
            total_bytes: 0,
            width: 0,
            height: 0,
            fps: 60,
            bitrate_bps: 12_000_000,
            sps_pps: Vec::new(),
            audio_asc: None,
        }
    }

    pub fn configure_stream(
        &mut self,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        sps_pps: Vec<u8>,
        audio_asc: Option<Vec<u8>>,
    ) {
        self.width = width;
        self.height = height;
        self.fps = fps;
        self.bitrate_bps = bitrate_bps;
        if !sps_pps.is_empty() {
            self.sps_pps = sps_pps;
        }
        self.audio_asc = audio_asc;
    }

    pub fn update_sps_pps(&mut self, sps_pps: Vec<u8>) {
        if !sps_pps.is_empty() && self.sps_pps.is_empty() {
            self.sps_pps = sps_pps;
        }
    }

    pub fn set_duration_sec(&mut self, duration_sec: u32) {
        let clamped = duration_sec.clamp(MIN_REPLAY_DURATION_SEC, MAX_REPLAY_DURATION_SEC);
        self.target_duration_100ns = (clamped as i64) * 10_000_000;
        self.trim();
    }

    pub fn clear(&mut self) {
        self.video_packets.clear();
        self.audio_packets.clear();
        self.total_bytes = 0;
        self.sps_pps.clear();
        self.audio_asc = None;
    }

    pub fn push_video(&mut self, pkt: EncodedVideoPacket) {
        if pkt.data.is_empty() {
            return;
        }
        // Discard leading non-keyframe packets until we observe the very first IDR keyframe
        if self.video_packets.is_empty() && !pkt.is_keyframe {
            return;
        }
        self.total_bytes += pkt.data.len();
        self.video_packets.push_back(pkt);
        self.trim();
    }

    pub fn push_audio(&mut self, pkt: EncodedAudioPacket) {
        if pkt.data.is_empty() {
            return;
        }
        if let Some(first_vid) = self.video_packets.front() {
            if pkt.pts_100ns + pkt.duration_100ns < first_vid.pts_100ns {
                return;
            }
        } else {
            return;
        }
        self.total_bytes += pkt.data.len();
        self.audio_packets.push_back(pkt);
        self.trim_audio_tail();
    }

    fn trim(&mut self) {
        let Some(latest_pts) = self.video_packets.back().map(|p| p.pts_100ns) else {
            return;
        };
        let cutoff = latest_pts - self.target_duration_100ns;

        // Only advance head to the next keyframe whose timestamp is <= cutoff, keeping
        // at least `target_duration_100ns` of playable video starting on an IDR keyframe.
        let mut next_kf_idx: Option<usize> = None;
        for (i, pkt) in self.video_packets.iter().enumerate().skip(1) {
            if pkt.is_keyframe {
                if pkt.pts_100ns <= cutoff {
                    next_kf_idx = Some(i);
                } else {
                    break;
                }
            }
        }

        if let Some(drop_count) = next_kf_idx {
            for _ in 0..drop_count {
                if let Some(removed) = self.video_packets.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.data.len());
                }
            }
        }
        self.trim_audio_tail();
    }

    fn trim_audio_tail(&mut self) {
        let Some(start_pts) = self.video_packets.front().map(|p| p.pts_100ns) else {
            while let Some(a) = self.audio_packets.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(a.data.len());
            }
            return;
        };
        while let Some(a) = self.audio_packets.front() {
            if a.pts_100ns < start_pts {
                if let Some(removed) = self.audio_packets.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.data.len());
                }
            } else {
                break;
            }
        }
    }

    pub fn stats(&self) -> ReplayStats {
        let span_sec = match (self.video_packets.front(), self.video_packets.back()) {
            (Some(first), Some(last)) => {
                ((last.pts_100ns + last.duration_100ns - first.pts_100ns).max(0) as f64)
                    / 10_000_000.0
            }
            _ => 0.0,
        };
        ReplayStats {
            total_bytes: self.total_bytes,
            span_sec,
            video_packets: self.video_packets.len(),
            audio_packets: self.audio_packets.len(),
        }
    }

    pub fn snapshot(&self) -> Option<ReplaySnapshot> {
        let first_kf_idx = self.video_packets.iter().position(|p| p.is_keyframe)?;
        let base_pts = self.video_packets[first_kf_idx].pts_100ns;
        let last_vid = self.video_packets.back()?;
        let last_vid_end = last_vid.pts_100ns + last_vid.duration_100ns;
        let duration_sec = ((last_vid_end - base_pts).max(0) as f64) / 10_000_000.0;
        if duration_sec <= 0.05 {
            return None;
        }

        let mut video_packets: Vec<EncodedVideoPacket> =
            Vec::with_capacity(self.video_packets.len() - first_kf_idx);
        for p in self.video_packets.iter().skip(first_kf_idx) {
            let mut copy = p.clone();
            copy.pts_100ns = (copy.pts_100ns - base_pts).max(0);
            video_packets.push(copy);
        }

        let mut audio_packets: Vec<EncodedAudioPacket> = Vec::with_capacity(self.audio_packets.len());
        for a in &self.audio_packets {
            if a.pts_100ns >= base_pts && a.pts_100ns <= last_vid_end + 1_000_000 {
                let mut copy = a.clone();
                copy.pts_100ns -= base_pts;
                audio_packets.push(copy);
            }
        }

        Some(ReplaySnapshot {
            width: self.width,
            height: self.height,
            fps: self.fps,
            bitrate_bps: self.bitrate_bps,
            sps_pps: self.sps_pps.clone(),
            audio_asc: self.audio_asc.clone(),
            video_packets,
            audio_packets,
            duration_sec,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_trims_on_keyframes_and_rebases_snapshot() {
        let mut rb = ReplayRingBuffer::new(10); // min 10s
        rb.configure_stream(1920, 1080, 60, 12_000_000, vec![0, 0, 0, 1, 0x67], None);

        // Push leading non-keyframe (ignored)
        rb.push_video(EncodedVideoPacket {
            data: vec![1, 2, 3],
            pts_100ns: 1_000_000,
            duration_100ns: 1_000_000,
            is_keyframe: false,
        });
        assert_eq!(rb.stats().video_packets, 0);

        // Push 16 seconds of 1-second GOPs (1 keyframe + 1 delta each second)
        for sec in 0..16i64 {
            let pts = sec * 10_000_000;
            rb.push_video(EncodedVideoPacket {
                data: vec![0xAA; 100],
                pts_100ns: pts,
                duration_100ns: 5_000_000,
                is_keyframe: true,
            });
            rb.push_audio(EncodedAudioPacket {
                data: vec![0xBB; 40],
                pts_100ns: pts + 1_000_000,
                duration_100ns: 2_000_000,
            });
            rb.push_video(EncodedVideoPacket {
                data: vec![0xCC; 50],
                pts_100ns: pts + 5_000_000,
                duration_100ns: 5_000_000,
                is_keyframe: false,
            });
        }

        let snap = rb.snapshot().unwrap();
        assert!(snap.video_packets[0].is_keyframe);
        assert_eq!(snap.video_packets[0].pts_100ns, 0);
        // Should retain roughly 10..11s (from sec=5 onward)
        assert!(snap.duration_sec >= 10.0 && snap.duration_sec <= 11.5);
        assert!(snap.audio_packets[0].pts_100ns >= 0);

        rb.clear();
        assert_eq!(rb.stats().total_bytes, 0);
        assert_eq!(rb.stats().video_packets, 0);
        assert!(rb.snapshot().is_none());
    }
}
