//! Only typed technical facts may cross the I/O diagnostic boundary. In
//! particular serde's Display can quote a captured value from a journal row.

use std::{fmt, io};

use serde::{Serialize, Serializer};

const MAX_CAUSE_BYTES: usize = 192;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TechnicalText {
    bytes: [u8; MAX_CAUSE_BYTES],
    len: u8,
}

impl TechnicalText {
    fn new(text: &str) -> Self {
        let mut result = Self { bytes: [0; MAX_CAUSE_BYTES], len: 0 };
        // Callers supply fixed technical vocabulary or typed package facts,
        // never arbitrary error Display or captured data. ASCII also removes control/terminal escape characters.
        for byte in text.bytes().take(MAX_CAUSE_BYTES) {
            result.bytes[result.len as usize] = if byte.is_ascii_graphic() || byte == b' ' { byte } else { b' ' };
            result.len += 1;
        }
        result
    }

    fn text(&self) -> &str {
        // Every stored byte was restricted to ASCII above.
        std::str::from_utf8(&self.bytes[..self.len as usize]).expect("technical diagnostic text is ASCII")
    }
}

impl fmt::Debug for TechnicalText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { fmt::Debug::fmt(self.text(), f) }
}

impl Serialize for TechnicalText {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.text())
    }
}

/// A producer explicitly marks a fixed technical message. An arbitrary string
/// inside io::Error cannot be treated as safe, even after truncation.
#[derive(Debug)]
struct TechnicalMessage(TechnicalText);

impl fmt::Display for TechnicalMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.0.text()) }
}
impl std::error::Error for TechnicalMessage {}

pub(crate) fn technical_error(kind: io::ErrorKind, message: &'static str) -> io::Error {
    io::Error::new(kind, TechnicalMessage(TechnicalText::new(message)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum IoCause {
    System,
    Kind,
    Technical { message: TechnicalText },
    Json {
        category: &'static str, line: usize, column: usize,
        #[serde(skip_serializing_if = "Option::is_none", serialize_with = "serialize_optional_kind")]
        io_kind: Option<io::ErrorKind>,
        #[serde(skip_serializing_if = "Option::is_none")]
        native_code: Option<i32>,
    },
    /// Unknown custom errors retain kind, but never arbitrary nested Display.
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum IoContext {
    Journal { stream: crate::protocol::StreamId, step: super::super::journal::JournalStep },
    Package { operation: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct IoFailure {
    #[serde(serialize_with = "serialize_kind")]
    kind: io::ErrorKind,
    cause: IoCause,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<IoContext>,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "serialize_optional_kind")]
    source_kind: Option<io::ErrorKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_native_code: Option<i32>,
}

fn serialize_kind<S: Serializer>(kind: &io::ErrorKind, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&format_args!("{kind:?}"))
}
fn serialize_optional_kind<S: Serializer>(kind: &Option<io::ErrorKind>, serializer: S) -> Result<S::Ok, S::Error> {
    match kind {
        Some(kind) => serializer.serialize_some(&format!("{kind:?}")),
        None => serializer.serialize_none(),
    }
}

impl std::error::Error for IoFailure {}

impl IoFailure {
    pub(crate) fn from_io(error: io::Error) -> Self {
        let mut detail = Self::new(&error);
        // serde's Error::source does not expose a native io::Error itself.
        // Its public consuming conversion does, without formatting its payload.
        let native = error.into_inner().and_then(Self::json_native_from_inner);
        if let (Some(code), IoCause::Json { native_code, .. }) = (native, &mut detail.cause) { *native_code = Some(code); }
        detail
    }

    fn json_native(error: io::Error) -> Option<i32> {
        let json = error.into_inner()?.downcast::<serde_json::Error>().ok()?;
        io::Error::from(*json).raw_os_error()
    }

    fn json_native_from_inner(inner: Box<dyn std::error::Error + Send + Sync>) -> Option<i32> {
        let inner = match inner.downcast::<serde_json::Error>() {
            Ok(json) => return io::Error::from(*json).raw_os_error(),
            Err(inner) => inner,
        };
        let inner = match inner.downcast::<super::super::journal::JournalError>() {
            Ok(journal) => return journal.source.and_then(Self::json_native),
            Err(inner) => inner,
        };
        match inner.downcast::<super::super::metadata::PackageError>() {
            Ok(package) => match *package {
                super::super::metadata::PackageError::Io { source, .. } => Self::json_native(source),
                _ => None,
            },
            Err(_) => None,
        }
    }

    pub(crate) fn new(error: &io::Error) -> Self {
        if let Some(detail) = error.get_ref().and_then(|source| source.downcast_ref::<Self>()) { return *detail; }
        if let Some(journal) = error.get_ref().and_then(|source| source.downcast_ref::<super::super::journal::JournalError>()) {
            return Self::wrapped(error.kind(), journal.source.as_ref(), IoContext::Journal { stream: journal.stream, step: journal.step });
        }
        if let Some(package) = error.get_ref().and_then(|source| source.downcast_ref::<super::super::metadata::PackageError>()) {
            if let super::super::metadata::PackageError::Io { operation, source } = package {
                return Self::wrapped(error.kind(), Some(source), IoContext::Package { operation: operation.message() });
            }
            // Every non-I/O PackageError field is an enum, integer or fixed
            // technical reason. Only the I/O variant contains arbitrary Display.
            return Self { kind: error.kind(), cause: IoCause::Technical { message: TechnicalText::new(&package.to_string()) },
                context: None, source_kind: None, source_native_code: None };
        }
        Self { kind: error.kind(), cause: Self::cause(error), context: None, source_kind: None, source_native_code: None }
    }

    fn wrapped(kind: io::ErrorKind, source: Option<&io::Error>, context: IoContext) -> Self {
        // Exactly one typed wrapper is inspected. Do not retain or traverse an
        // arbitrary recursive Error::source chain. Production wrappers contain
        // OS, technical or serde errors, whose safe facts are extracted below.
        Self { kind, cause: source.map_or(IoCause::Unavailable, Self::cause), context: Some(context),
            source_kind: source.map(io::Error::kind), source_native_code: source.and_then(io::Error::raw_os_error) }
    }

    fn cause(error: &io::Error) -> IoCause {
        if let Some(detail) = error.get_ref().and_then(|source| source.downcast_ref::<Self>()) {
            detail.cause
        } else if error.raw_os_error().is_some() {
            IoCause::System
        } else if let Some(message) = error.get_ref().and_then(|source| source.downcast_ref::<TechnicalMessage>()) {
            IoCause::Technical { message: message.0 }
        } else if let Some(json) = error.get_ref().and_then(|source| source.downcast_ref::<serde_json::Error>()) {
            let category = match json.classify() {
                serde_json::error::Category::Io => "io",
                serde_json::error::Category::Syntax => "syntax",
                serde_json::error::Category::Data => "data",
                serde_json::error::Category::Eof => "eof",
            };
            IoCause::Json { category, line: json.line(), column: json.column(), io_kind: json.io_error_kind(),
                native_code: None }
        } else if error.get_ref().is_some_and(|source| source.is::<std::time::SystemTimeError>()) {
            IoCause::Technical { message: TechnicalText::new("The system clock precedes UNIX epoch") }
        } else if error.get_ref().is_none() {
            IoCause::Kind
        } else {
            IoCause::Unavailable
        }
    }
}

impl fmt::Display for IoFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "I/O {:?}", self.kind)?;
        if let Some(context) = self.context {
            match context {
                IoContext::Journal { stream, step } => write!(f, ": {stream:?} journal {step:?}")?,
                IoContext::Package { operation } => write!(f, ": {operation}")?,
            }
        }
        if let Some(kind) = self.source_kind { write!(f, ", source I/O {kind:?}")?; }
        if let Some(code) = self.source_native_code { write!(f, " (system code {code})")?; }
        match self.cause {
            IoCause::Technical { message } => write!(f, ": {}", message.text()),
            IoCause::Json { category, line, column, io_kind, native_code } => {
                write!(f, ": JSON {category} at line {line}, column {column}")?;
                if let Some(kind) = io_kind { write!(f, ", source I/O {kind:?}")?; }
                if let Some(code) = native_code { write!(f, " (system code {code})")?; }
                Ok(())
            },
            IoCause::System | IoCause::Kind => Ok(()),
            IoCause::Unavailable => f.write_str(": custom cause withheld"),
        }
    }
}
