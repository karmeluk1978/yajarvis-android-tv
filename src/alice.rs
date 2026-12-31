//! Локальный интерфейс штатной Алисы (127.0.0.1:9875): u32 LE + protobuf `QuasarMessage`.
//! Номера полей — из схем Quasar (remoting.proto, alice_state.proto).
//! События содержат OAuth-токен аккаунта: содержимое кадров никогда не пишется в лог.

use std::io::{self, Read, Write};

const MAX_FRAME: usize = 512 * 1024;
/// State: LISTENING = 1, SPEAKING = 2, BUSY = 3.
const SPEAKING: u64 = 2;
const BUSY: u64 = 3;
/// AliceCapabilityListenerMethod.Method: TTS_COMPLETED = 1, TTS_STARTED = 6.
const EVENT_TTS_COMPLETED: u64 = 1;
const EVENT_TTS_STARTED: u64 = 6;

fn varint(mut v: u64, b: &mut Vec<u8>) {
    while v >= 0x80 {
        b.push(v as u8 | 0x80);
        v >>= 7;
    }
    b.push(v as u8);
}

fn pb_int(field: u64, v: u64, b: &mut Vec<u8>) {
    varint(field << 3, b);
    varint(v, b);
}

fn pb_bytes(field: u64, v: &[u8], b: &mut Vec<u8>) {
    varint(field << 3 | 2, b);
    varint(v.len() as u64, b);
    b.extend_from_slice(v);
}

fn rpc_frame(field: u64, payload: &[u8]) -> Vec<u8> {
    let mut remote = vec![];
    pb_bytes(7, b"AliceCapability", &mut remote);
    pb_bytes(field, payload, &mut remote);
    let mut env = vec![];
    pb_bytes(252, &remote, &mut env);
    pb_int(253, 210, &mut env);
    let mut out = (env.len() as u32).to_le_bytes().to_vec();
    out.extend(env);
    out
}

pub fn subscribe_frame() -> Vec<u8> {
    let mut sub = vec![];
    pb_bytes(1, b"AliceCapability", &mut sub);
    rpc_frame(20, &sub)
}

/// CANCEL_DIALOG_AND_CLEAR_QUEUE: обрывает собственный ответ Алисы.
pub fn cancel_frame() -> Vec<u8> {
    let mut method = vec![];
    pb_int(1, 6, &mut method);
    rpc_frame(8, &method)
}

/// START_CONVERSATION: открывает слушание без кнопки и фразы-активатора.
/// Совпадает с кадром кнопки Алисы (method=2, events=true, source_id="button").
pub fn start_conversation_frame() -> Vec<u8> {
    let mut method = vec![];
    pb_int(1, 2, &mut method);
    pb_int(3, 1, &mut method);
    pb_bytes(4, b"button", &mut method);
    rpc_frame(8, &method)
}

/// STOP_CONVERSATION: закрывает слушание, не останавливая музыку.
pub fn stop_conversation_frame() -> Vec<u8> {
    let mut method = vec![];
    pb_int(1, 3, &mut method);
    rpc_frame(8, &method)
}

/// START_VOCALIZE: дословно произнести фразу голосом Алисы.
pub fn vocalize_frame(text: &str) -> Vec<u8> {
    let mut directive = vec![];
    pb_bytes(1, text.as_bytes(), &mut directive);
    pb_int(2, 1, &mut directive);
    let mut method = vec![];
    pb_int(1, 18, &mut method);
    pb_int(3, 1, &mut method);
    pb_bytes(13, &directive, &mut method);
    rpc_frame(8, &method)
}

enum Field<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}

fn read_varint(data: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *data.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

/// Поля сообщения; `None` — повреждённые данные.
fn fields(data: &[u8]) -> Option<Vec<(u64, Field<'_>)>> {
    let mut at = 0;
    let mut out = vec![];
    while at < data.len() {
        let key = read_varint(data, &mut at)?;
        let value = match key & 7 {
            0 => Field::Int(read_varint(data, &mut at)?),
            2 => {
                let len = usize::try_from(read_varint(data, &mut at)?).ok()?;
                let end = at.checked_add(len)?;
                let bytes = data.get(at..end)?;
                at = end;
                Field::Bytes(bytes)
            }
            wire @ (1 | 5) => {
                at = at.checked_add(if wire == 1 { 8 } else { 4 })?;
                if at > data.len() {
                    return None;
                }
                continue;
            }
            _ => return None,
        };
        out.push((key >> 3, value));
    }
    Some(out)
}

fn bytes<'a>(f: &[(u64, Field<'a>)], n: u64) -> Option<&'a [u8]> {
    f.iter().rev().find_map(|(k, v)| match v {
        Field::Bytes(b) if *k == n => Some(*b),
        _ => None,
    })
}

fn int(f: &[(u64, Field<'_>)], n: u64) -> u64 {
    f.iter()
        .rev()
        .find_map(|(k, v)| match v {
            Field::Int(i) if *k == n => Some(*i),
            _ => None,
        })
        .unwrap_or(0)
}

#[derive(Debug, PartialEq)]
pub struct Heard {
    pub request_id: String,
    pub text: String,
}

/// Окончательный распознанный текст из события STATE_CHANGED.
pub fn parse_heard(envelope: &[u8]) -> Option<Heard> {
    let env = fields(envelope)?;
    let remote = fields(bytes(&env, 252)?)?;
    let event = fields(bytes(&remote, 18)?)?;
    let state = fields(bytes(&event, 2)?)?;
    let request = fields(bytes(&state, 15)?)?;
    let text = std::str::from_utf8(bytes(&request, 1)?).ok()?.trim();
    // Некоторые прошивки не ставят is_final: тогда ждём, пока Алиса перестанет слушать.
    let done = int(&request, 2) != 0 || matches!(int(&state, 1), SPEAKING | BUSY);
    if text.is_empty() || !done {
        return None;
    }
    let request_id = bytes(&state, 7)
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or_default();
    Some(Heard {
        request_id: request_id.to_owned(),
        text: text.to_owned(),
    })
}

/// События TTS в потоке подписки `AliceCapability`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtsEvent {
    Started,
    Completed,
}

/// Распознаёт TTS_STARTED (6) и TTS_COMPLETED (1); остальные события игнорируются.
pub fn parse_tts_event(envelope: &[u8]) -> Option<TtsEvent> {
    let env = fields(envelope)?;
    let remote = fields(bytes(&env, 252)?)?;
    let event = fields(bytes(&remote, 18)?)?;
    let code = event.iter().rev().find_map(|(k, v)| match v {
        Field::Int(i) if *k == 1 => Some(*i),
        _ => None,
    })?;
    match code {
        EVENT_TTS_STARTED => Some(TtsEvent::Started),
        EVENT_TTS_COMPLETED => Some(TtsEvent::Completed),
        _ => None,
    }
}

pub fn read_frame(from: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0; 4];
    from.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad frame size"));
    }
    let mut body = vec![0; len];
    from.read_exact(&mut body)?;
    Ok(body)
}

pub fn send(to: &mut impl Write, frame: &[u8]) -> io::Result<()> {
    to.write_all(frame)?;
    to.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    fn event(state: u64, text: &str, is_final: bool) -> Vec<u8> {
        let mut request = vec![];
        pb_bytes(1, text.as_bytes(), &mut request);
        pb_int(2, is_final as u64, &mut request);
        let mut st = vec![];
        pb_int(1, state, &mut st);
        pb_bytes(7, b"req-1", &mut st);
        pb_bytes(15, &request, &mut st);
        let mut ev = vec![];
        pb_int(1, 0, &mut ev);
        pb_bytes(2, &st, &mut ev);
        rpc_frame(18, &ev)[4..].to_vec()
    }

    // Те же байты, что сработали на колонке при ручной проверке.
    #[test]
    fn frames_match_verified_bytes() {
        assert_eq!(
            hex(&cancel_frame()),
            "1c000000e20f153a0f416c6963654361706162696c69747942020806e80fd201"
        );
        assert_eq!(
            hex(&subscribe_frame()),
            "2c000000e20f253a0f416c6963654361706162696c697479a201110a0f416c6963654361706162696c697479e80fd201"
        );
    }

    // START_CONVERSATION и STOP_CONVERSATION совпадают с кадрами из протокола кнопки Алисы.
    #[test]
    fn conversation_frames_match_protocol_fixtures() {
        assert_eq!(
            hex(&start_conversation_frame()),
            "26000000e20f1f3a0f416c6963654361706162696c697479420c080218012206627574746f6ee80fd201"
        );
        assert_eq!(
            hex(&stop_conversation_frame()),
            "1c000000e20f153a0f416c6963654361706162696c69747942020803e80fd201"
        );
    }

    #[test]
    fn parses_tts_events_only() {
        let tts = |code: u64| {
            let mut ev = vec![];
            pb_int(1, code, &mut ev);
            rpc_frame(18, &ev)[4..].to_vec()
        };
        assert_eq!(parse_tts_event(&tts(6)), Some(TtsEvent::Started));
        assert_eq!(parse_tts_event(&tts(1)), Some(TtsEvent::Completed));
        assert_eq!(parse_tts_event(&tts(0)), None);
        assert_eq!(parse_tts_event(&event(1, "текст", true)), None);
        assert_eq!(parse_tts_event(&[0xff, 0xff]), None);
    }

    #[test]
    fn takes_only_finished_text() {
        assert_eq!(parse_heard(&event(1, "который", false)), None);
        assert_eq!(parse_heard(&event(1, "  ", true)), None);
        let heard = Heard {
            request_id: "req-1".into(),
            text: "который час".into(),
        };
        assert_eq!(parse_heard(&event(1, "который час", true)), Some(heard));
        assert!(parse_heard(&event(3, "который час", false)).is_some());
    }

    #[test]
    fn garbage_is_ignored() {
        assert_eq!(parse_heard(&[0xff, 0xff, 0xff]), None);
        let full = event(1, "тест", true);
        for cut in 0..full.len() {
            let _ = parse_heard(&full[..cut]);
        }
        assert!(read_frame(&mut &[0xff, 0xff, 0xff, 0xff][..]).is_err());
    }
}
