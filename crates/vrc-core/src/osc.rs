//! VRChat OSC UDP client and packet encoders for `/chatbox/input` and `/chatbox/typing`.
//!
//! Sends fire-and-forget UDP packets to VRChat's local OSC receiver (default `127.0.0.1:9000`),
//! enforces Unicode character chunking, and tracks send cooldown intervals.

use std::net::UdpSocket;
use std::time::{Duration, Instant};

use rosc::{encoder, OscMessage, OscPacket, OscType};
use thiserror::Error;
use tracing::debug;

use crate::config::OscConfig;

/// Errors produced while binding the UDP socket, encoding an OSC packet, or transmitting datagrams.
#[derive(Debug, Error)]
pub enum OscError {
    #[error("failed to bind local UDP socket: {0}")]
    Bind(#[source] std::io::Error),
    #[error("failed to encode OSC packet: {0}")]
    Encode(#[from] rosc::OscError),
    #[error("failed to send UDP packet to {target}: {source}")]
    Send {
        target: String,
        #[source]
        source: std::io::Error,
    },
}

/// VRChat OSC UDP client for `/chatbox/input` and `/chatbox/typing`.
pub struct OscClient {
    socket: UdpSocket,
    config: OscConfig,
    last_sent_at: Option<Instant>,
}

impl OscClient {
    /// Bind an ephemeral local UDP socket configured to send OSC packets to `config.host:config.port`.
    pub fn new(config: OscConfig) -> Result<Self, OscError> {
        let socket = UdpSocket::bind("0.0.0.0:0").map_err(OscError::Bind)?;
        Ok(Self {
            socket,
            config,
            last_sent_at: None,
        })
    }

    /// Formatted `"host:port"` destination string for VRChat's OSC receiver.
    pub fn target_addr(&self) -> String {
        format!("{}:{}", self.config.host, self.config.port)
    }

    /// Split long text into chunks not exceeding `max_chars_per_message` Unicode scalar values.
    pub fn split_message(&self, text: &str) -> Vec<String> {
        let max_chars = self.config.max_chars_per_message.max(1);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }

        let mut chunks = Vec::new();
        let mut current = String::new();
        let mut count = 0usize;

        for ch in trimmed.chars() {
            if count == max_chars {
                chunks.push(std::mem::take(&mut current));
                count = 0;
            }
            current.push(ch);
            count += 1;
        }
        if !current.is_empty() {
            chunks.push(current);
        }
        chunks
    }

    /// Returns remaining cooldown duration before the next chatbox message should be sent.
    pub fn remaining_cooldown(&self) -> Duration {
        let Some(last) = self.last_sent_at else {
            return Duration::ZERO;
        };
        let min_interval = Duration::from_millis(self.config.min_send_interval_ms);
        min_interval.saturating_sub(last.elapsed())
    }

    /// Send a single chatbox message immediately (`/chatbox/input`, `[String, Bool(true)]`).
    ///
    /// Uses VRChat's 2-argument form which plays the default notification sound effect.
    pub fn send_chatbox_input(&mut self, text: &str, immediate: bool) -> Result<(), OscError> {
        let packet = encode_chatbox_input(text, immediate)?;
        self.send_raw(&packet)?;
        self.last_sent_at = Some(Instant::now());
        debug!(target = %self.target_addr(), chars = text.chars().count(), immediate, "Sent OSC /chatbox/input");
        Ok(())
    }

    /// Send a single chatbox message with explicit notification sound control
    /// (`/chatbox/input`, `[String, Bool(immediate), Bool(play_sfx)]`).
    ///
    /// Pass `play_sfx = false` to update or clear the bubble silently without chiming.
    pub fn send_chatbox_input_with_sfx(
        &mut self,
        text: &str,
        immediate: bool,
        play_sfx: bool,
    ) -> Result<(), OscError> {
        let packet = encode_chatbox_input_with_sfx(text, immediate, play_sfx)?;
        self.send_raw(&packet)?;
        self.last_sent_at = Some(Instant::now());
        debug!(
            target = %self.target_addr(),
            chars = text.chars().count(),
            immediate,
            play_sfx,
            "Sent OSC /chatbox/input (with sfx flag)"
        );
        Ok(())
    }

    /// Update VRChat chatbox typing indicator (`/chatbox/typing`, `[Bool]`).
    pub fn send_typing(&self, typing: bool) -> Result<(), OscError> {
        if !self.config.send_typing_indicator {
            return Ok(());
        }
        let packet = encode_chatbox_typing(typing)?;
        self.send_raw(&packet)?;
        debug!(target = %self.target_addr(), typing, "Sent OSC /chatbox/typing");
        Ok(())
    }

    fn send_raw(&self, bytes: &[u8]) -> Result<(), OscError> {
        let target = self.target_addr();
        self.socket
            .send_to(bytes, &target)
            .map_err(|source| OscError::Send { target, source })?;
        Ok(())
    }
}

/// Encode a VRChat `/chatbox/input` OSC UDP packet with `(text, immediate)` arguments.
pub fn encode_chatbox_input(text: &str, immediate: bool) -> Result<Vec<u8>, OscError> {
    let msg = OscPacket::Message(OscMessage {
        addr: "/chatbox/input".to_string(),
        args: vec![OscType::String(text.to_string()), OscType::Bool(immediate)],
    });
    Ok(encoder::encode(&msg)?)
}

/// Encode a VRChat `/chatbox/input` OSC UDP packet with `(text, immediate, play_sfx)` arguments.
///
/// VRChat treats the third boolean as whether to play the chatbox notification sound.
pub fn encode_chatbox_input_with_sfx(
    text: &str,
    immediate: bool,
    play_sfx: bool,
) -> Result<Vec<u8>, OscError> {
    let msg = OscPacket::Message(OscMessage {
        addr: "/chatbox/input".to_string(),
        args: vec![
            OscType::String(text.to_string()),
            OscType::Bool(immediate),
            OscType::Bool(play_sfx),
        ],
    });
    Ok(encoder::encode(&msg)?)
}

/// Encode a VRChat `/chatbox/typing` OSC UDP packet with a single boolean typing flag.
pub fn encode_chatbox_typing(typing: bool) -> Result<Vec<u8>, OscError> {
    let msg = OscPacket::Message(OscMessage {
        addr: "/chatbox/typing".to_string(),
        args: vec![OscType::Bool(typing)],
    });
    Ok(encoder::encode(&msg)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_and_decode_chatbox_input() {
        let bytes = encode_chatbox_input("你好 VRChat", true).expect("encode");
        let (_, packet) = rosc::decoder::decode_udp(&bytes).expect("decode");
        match packet {
            OscPacket::Message(msg) => {
                assert_eq!(msg.addr, "/chatbox/input");
                assert_eq!(
                    msg.args,
                    vec![
                        OscType::String("你好 VRChat".to_string()),
                        OscType::Bool(true)
                    ]
                );
            }
            _ => panic!("expected OscPacket::Message"),
        }
    }

    #[test]
    fn encode_and_decode_chatbox_input_with_sfx() {
        let bytes = encode_chatbox_input_with_sfx("こんにちは", true, false).expect("encode");
        let (_, packet) = rosc::decoder::decode_udp(&bytes).expect("decode");
        match packet {
            OscPacket::Message(msg) => {
                assert_eq!(msg.addr, "/chatbox/input");
                assert_eq!(
                    msg.args,
                    vec![
                        OscType::String("こんにちは".to_string()),
                        OscType::Bool(true),
                        OscType::Bool(false),
                    ]
                );
            }
            _ => panic!("expected OscPacket::Message"),
        }

        let clear_bytes = encode_chatbox_input_with_sfx("", true, false).expect("encode clear");
        let (_, clear_packet) = rosc::decoder::decode_udp(&clear_bytes).expect("decode clear");
        match clear_packet {
            OscPacket::Message(msg) => {
                assert_eq!(msg.addr, "/chatbox/input");
                assert_eq!(
                    msg.args,
                    vec![
                        OscType::String(String::new()),
                        OscType::Bool(true),
                        OscType::Bool(false),
                    ]
                );
            }
            _ => panic!("expected OscPacket::Message"),
        }
    }

    #[test]
    fn split_message_respects_unicode_char_limit() {
        let mut cfg = OscConfig::default();
        cfg.max_chars_per_message = 4;
        let client = OscClient::new(cfg).expect("client");
        let chunks = client.split_message("你好世界和平");
        assert_eq!(chunks, vec!["你好世界".to_string(), "和平".to_string()]);
    }
}
