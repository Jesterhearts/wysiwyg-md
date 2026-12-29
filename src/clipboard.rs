use std::io;
use std::io::Write;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

enum Backend {
    #[cfg_attr(test, allow(dead_code))]
    System {
        inner: Option<arboard::Clipboard>,
        osc52: bool,
    },
    #[cfg(test)]
    Memory,
    #[cfg(test)]
    Failing(&'static str),
}

pub(crate) struct Clipboard {
    backend: Backend,
    fallback: Option<String>,
}

impl Clipboard {
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn system() -> Self {
        Self {
            backend: Backend::System {
                inner: None,
                osc52: true,
            },
            fallback: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn in_memory() -> Self {
        Self {
            backend: Backend::Memory,
            fallback: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn failing(message: &'static str) -> Self {
        Self {
            backend: Backend::Failing(message),
            fallback: None,
        }
    }

    pub(crate) fn copy(
        &mut self,
        text: &str,
    ) -> Result<(), String> {
        self.fallback = Some(text.to_owned());
        match &mut self.backend {
            Backend::System { inner, osc52 } => {
                if ensure_system(inner)
                    .and_then(|clip| clip.set_text(text.to_owned()).map_err(|e| e.to_string()))
                    .is_ok()
                {
                    return Ok(());
                }
                *inner = None;
                if *osc52 {
                    let _ = write_osc52(&mut io::stdout(), text);
                }
                Ok(())
            }
            #[cfg(test)]
            Backend::Memory => Ok(()),
            #[cfg(test)]
            Backend::Failing(msg) => Err((*msg).into()),
        }
    }

    pub(crate) fn paste(&mut self) -> Result<String, String> {
        match &mut self.backend {
            Backend::System { inner, .. } => match ensure_system(inner) {
                Ok(clip) => match clip.get_text() {
                    Ok(text) => Ok(text),
                    Err(arboard::Error::ContentNotAvailable) => Ok(String::new()),
                    Err(err) => {
                        *inner = None;
                        self.fallback.clone().ok_or_else(|| err.to_string())
                    }
                },
                Err(err) => self.fallback.clone().ok_or(err),
            },
            #[cfg(test)]
            Backend::Memory => Ok(self.fallback.clone().unwrap_or_default()),
            #[cfg(test)]
            Backend::Failing(msg) => Err((*msg).into()),
        }
    }
}

fn ensure_system(slot: &mut Option<arboard::Clipboard>) -> Result<&mut arboard::Clipboard, String> {
    if slot.is_none() {
        *slot = Some(arboard::Clipboard::new().map_err(|e| e.to_string())?);
    }
    Ok(slot.as_mut().expect("clipboard initialized"))
}

pub(crate) fn format_osc52(text: &str) -> String {
    let encoded = BASE64.encode(text.as_bytes());
    format!("\x1b]52;c;{encoded}\x1b\\")
}

fn write_osc52(
    out: &mut impl Write,
    text: &str,
) -> io::Result<()> {
    out.write_all(format_osc52(text).as_bytes())?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::Clipboard;
    use super::format_osc52;

    #[test]
    fn in_memory_clipboard_round_trips_text() {
        let mut clip = Clipboard::in_memory();
        assert_eq!(clip.paste().unwrap(), "");
        clip.copy("hello **world**").unwrap();
        assert_eq!(clip.paste().unwrap(), "hello **world**");
    }

    #[test]
    fn osc52_encodes_utf8_clipboard_payload() {
        assert_eq!(format_osc52("hello"), "\x1b]52;c;aGVsbG8=\x1b\\");
    }
}
