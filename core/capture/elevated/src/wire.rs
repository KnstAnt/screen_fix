use std::{ffi::OsString, num::{NonZeroU32, NonZeroU64}};

use screen_fix_protocol::{
    QpcFrequency,
    ipc::{
        ProcessInstance,
        elevated::attachment::{self, ConnectionId, HEADER_BYTES, Role, SCOPE_BYTES, Scope, Transition},
    },
};
use windows_sys::Win32::System::Performance::QueryPerformanceFrequency;

use crate::{
    deadline::Deadline,
    pipe::{Name, Pipe},
    secret::{Secret, erase, hmac, random},
    win::{Failure, Result},
};

const BOOTSTRAP_MAGIC: [u8; 4] = *b"SFBT";
const BOOTSTRAP_BYTES: usize = 8 + 16 + SCOPE_BYTES + 32;
const MAX_PAYLOAD: usize = Transition::Challenge.payload_len();
const MAX_FRAME: usize = HEADER_BYTES + MAX_PAYLOAD;

pub(crate) struct Bootstrap {
    pub(crate) connection: ConnectionId,
    pub(crate) scope: Scope,
    secret: Secret<32>,
}

impl Bootstrap {
    /// The secret is generated in its final heap location (E4).
    pub(crate) fn new(scope: Scope) -> Result<Box<Self>> {
        let mut connection = [0u8; 16];
        random(&mut connection)?;
        let connection = ConnectionId::new(connection).map_err(|_| Failure::Cryptography)?;
        let mut bootstrap = Box::new(Self { connection, scope, secret: Secret::zeroed() });
        bootstrap.secret.randomize()?;
        Ok(bootstrap)
    }

    pub(crate) fn send(&self, pipe: &mut Pipe, deadline: Deadline<'_>) -> Result<()> {
        let mut record = Secret::<BOOTSTRAP_BYTES>::zeroed();
        record.bytes_mut()[..4].copy_from_slice(&BOOTSTRAP_MAGIC);
        record.bytes_mut()[4..6].copy_from_slice(&attachment::VERSION.to_le_bytes());
        record.bytes_mut()[8..24].copy_from_slice(&self.connection.as_bytes());
        record.bytes_mut()[24..24 + SCOPE_BYTES].copy_from_slice(&self.scope.encode());
        record.bytes_mut()[24 + SCOPE_BYTES..].copy_from_slice(self.secret.bytes());
        pipe.write(record.bytes(), deadline)
    }

    /// The received secret is copied straight into its final heap location;
    /// the record buffer is erased on drop (E4).
    pub(crate) fn receive(pipe: &mut Pipe, deadline: Deadline<'_>) -> Result<Box<Self>> {
        let mut record = Secret::<BOOTSTRAP_BYTES>::zeroed();
        pipe.read_exact(record.bytes_mut(), deadline)?;
        pipe.expect_eof(deadline)?;
        if record.bytes()[..4] != BOOTSTRAP_MAGIC
            || record.bytes()[4..6] != attachment::VERSION.to_le_bytes()
            || record.bytes()[6..8] != [0, 0]
        {
            return Err(Failure::Protocol);
        }
        let mut connection = [0; 16];
        connection.copy_from_slice(&record.bytes()[8..24]);
        let connection = ConnectionId::new(connection).map_err(|_| Failure::Protocol)?;
        let scope = Scope::decode(&record.bytes()[24..24 + SCOPE_BYTES]).map_err(|_| Failure::Protocol)?;
        let mut bootstrap = Box::new(Self { connection, scope, secret: Secret::zeroed() });
        bootstrap.secret.bytes_mut().copy_from_slice(&record.bytes()[24 + SCOPE_BYTES..]);
        if *bootstrap.secret.bytes() == [0; 32] { return Err(Failure::Protocol) }
        Ok(bootstrap)
    }

    pub(crate) fn name(&self, role: Role) -> Result<Name> {
        const DOMAIN: &[u8] = b"ScreenFix/elevation/name/v1\0";
        let mut input = [0u8; DOMAIN.len() + 1];
        let domain = DOMAIN;
        input[..domain.len()].copy_from_slice(domain);
        input[domain.len()] = role as u8;
        let mut digest = Secret::zeroed();
        hmac(&self.secret, &input[..=domain.len()], &mut digest)?;
        Ok(Name::hex("lane.", digest.bytes(), role.suffix()))
    }

    pub(crate) fn bind_client(&self, pipe: &mut Pipe, role: Role, deadline: Deadline<'_>) -> Result<()> {
        let mut request = Secret::<MAX_PAYLOAD>::zeroed();
        request.bytes_mut()[..SCOPE_BYTES].copy_from_slice(&self.scope.encode());
        random(&mut request.bytes_mut()[SCOPE_BYTES..])?;
        self.send_frame(pipe, role, Transition::Challenge, request.bytes(), deadline)?;
        let mut reply = Secret::zeroed();
        self.receive_frame(pipe, role, Transition::Proof, deadline, &mut reply)?;
        let actual = (&reply.bytes()[..32]).try_into().map_err(|_| Failure::Protocol)?;
        let mut expected = Secret::zeroed();
        self.proof(role, request.bytes(), &mut expected)?;
        if !crate::secret::matches(expected.bytes(), actual) { return Err(Failure::Protocol) }
        Ok(())
    }

    pub(crate) fn bind_server(&self, pipe: &mut Pipe, role: Role, deadline: Deadline<'_>) -> Result<()> {
        let mut request = Secret::zeroed();
        self.receive_frame(pipe, role, Transition::Challenge, deadline, &mut request)?;
        if Scope::decode(&request.bytes()[..SCOPE_BYTES]).map_err(|_| Failure::Protocol)? != self.scope
            || request.bytes()[SCOPE_BYTES..].iter().all(|&byte| byte == 0)
        {
            return Err(Failure::Protocol);
        }
        let mut proof = Secret::zeroed();
        self.proof(role, &request.bytes()[..MAX_PAYLOAD], &mut proof)?;
        self.send_frame(pipe, role, Transition::Proof, proof.bytes(), deadline)
    }

    pub(crate) fn send_seal(&self, control: &mut Pipe, transition: Transition, deadline: Deadline<'_>) -> Result<()> {
        self.send_frame(control, Role::Control, transition, &self.scope.encode(), deadline)
    }

    pub(crate) fn receive_seal(&self, control: &mut Pipe, transition: Transition, deadline: Deadline<'_>) -> Result<()> {
        let mut frame = Secret::zeroed();
        self.receive_frame(control, Role::Control, transition, deadline, &mut frame)?;
        let scope = Scope::decode(&frame.bytes()[..SCOPE_BYTES]).map_err(|_| Failure::Protocol)?;
        if scope != self.scope { return Err(Failure::Protocol) }
        Ok(())
    }

    fn proof(&self, role: Role, request: &[u8], digest: &mut Secret<32>) -> Result<()> {
        const DOMAIN: &[u8] = b"ScreenFix/elevation/proof/v1\0";
        let domain = DOMAIN;
        let mut transcript = Secret::<{ DOMAIN.len() + 1 + MAX_FRAME }>::zeroed();
        transcript.bytes_mut()[..domain.len()].copy_from_slice(domain);
        transcript.bytes_mut()[domain.len()] = role as u8;
        let body = &mut transcript.bytes_mut()[domain.len() + 1..];
        let header = attachment::header(role, Transition::Challenge, self.connection).map_err(|_| Failure::Protocol)?;
        body[..HEADER_BYTES].copy_from_slice(&header);
        body[HEADER_BYTES..].copy_from_slice(request);
        hmac(&self.secret, transcript.bytes(), digest)
    }

    fn send_frame(
        &self, pipe: &mut Pipe, role: Role, transition: Transition, payload: &[u8], deadline: Deadline<'_>,
    ) -> Result<()> {
        if payload.len() != transition.payload_len() { return Err(Failure::Protocol) }
        let mut frame = Secret::<MAX_FRAME>::zeroed();
        let header = attachment::header(role, transition, self.connection).map_err(|_| Failure::Protocol)?;
        frame.bytes_mut()[..HEADER_BYTES].copy_from_slice(&header);
        let length = HEADER_BYTES + payload.len();
        frame.bytes_mut()[HEADER_BYTES..length].copy_from_slice(payload);
        pipe.write(&frame.bytes()[..length], deadline)
    }

    fn receive_frame(
        &self, pipe: &mut Pipe, role: Role, transition: Transition, deadline: Deadline<'_>,
        payload: &mut Secret<MAX_PAYLOAD>,
    ) -> Result<()> {
        let mut frame = Secret::<MAX_FRAME>::zeroed();
        let expected = HEADER_BYTES + transition.payload_len();
        let check = |header: &[u8]| {
            attachment::check_header(header, role, transition, self.connection).map_err(|_| Failure::Protocol)
        };
        // A client checks the header before it reads the payload.
        let length = pipe.read_frame(frame.bytes_mut(), HEADER_BYTES, |header| {
            check(header).map(|()| transition.payload_len())
        }, deadline)?;
        if length != expected {
            return Err(Failure::Protocol);
        }
        check(&frame.bytes()[..HEADER_BYTES])?;
        payload.bytes_mut()[..transition.payload_len()].copy_from_slice(&frame.bytes()[HEADER_BYTES..expected]);
        Ok(())
    }
}

pub(crate) fn frequency() -> Result<QpcFrequency> {
    let mut value = 0i64;
    if unsafe { QueryPerformanceFrequency(&mut value) } == 0 {
        return Err(Failure::Protocol);
    }
    let value = u64::try_from(value).map_err(|_| Failure::Protocol)?;
    Ok(QpcFrequency(NonZeroU64::new(value).ok_or(Failure::Protocol)?))
}

pub(crate) struct LaunchArguments {
    pub(crate) parent: ProcessInstance,
    pub(crate) rendezvous: Secret<16>,
}

impl LaunchArguments {
    pub(crate) fn command(&self) -> String {
        use std::fmt::Write;
        let mut command = format!("{} {} {} ", attachment::VERSION,
            self.parent.pid, self.parent.creation_filetime);
        for byte in self.rendezvous.bytes() {
            write!(&mut command, "{byte:02x}").expect("format rendezvous ID");
        }
        command
    }

    /// The rendezvous ID is decoded into its final heap location, and the
    /// argument text is erased (E4).
    pub(crate) fn parse(mut arguments: impl Iterator<Item = OsString>) -> Result<Box<Self>> {
        fn next(arguments: &mut impl Iterator<Item = OsString>) -> Result<String> {
            arguments.next().and_then(|value| value.into_string().ok()).ok_or(Failure::Arguments)
        }
        fn canonical(s: &str) -> Result<u64> {
            if s.is_empty() || s.starts_with('0') || !s.bytes().all(|c| c.is_ascii_digit()) {
                return Err(Failure::Arguments);
            }
            s.parse().map_err(|_| Failure::Arguments)
        }
        let version = canonical(&next(&mut arguments)?)?;
        if version != u64::from(attachment::VERSION) { return Err(Failure::Arguments) }
        let pid = canonical(&next(&mut arguments)?)?;
        let pid = u32::try_from(pid).ok().and_then(NonZeroU32::new).ok_or(Failure::Arguments)?;
        let birth = canonical(&next(&mut arguments)?)?;
        let mut token = next(&mut arguments)?.into_bytes();
        let parsed = (|| {
            if token.len() != 32 || arguments.next().is_some() { return Err(Failure::Arguments) }
            let hex = |c: u8| match c {
                b'0'..=b'9' => Ok(c - b'0'),
                b'a'..=b'f' => Ok(c - b'a' + 10),
                _ => Err(Failure::Arguments),
            };
            let mut parsed = Box::new(Self {
                parent: ProcessInstance { pid, creation_filetime: birth }, rendezvous: Secret::zeroed(),
            });
            for (byte, pair) in parsed.rendezvous.bytes_mut().iter_mut().zip(token.chunks_exact(2)) {
                *byte = (hex(pair[0])? << 4) | hex(pair[1])?;
            }
            if *parsed.rendezvous.bytes() == [0; 16] { return Err(Failure::Arguments) }
            Ok(parsed)
        })();
        erase(&mut token);
        parsed
    }

    pub(crate) fn bootstrap(&self) -> Name { Name::hex("boot.", self.rendezvous.bytes(), ".bootstrap") }
}

#[cfg(test)]
mod tests {
    use std::os::windows::ffi::OsStringExt;

    use super::*;

    const TOKEN: &str = "00112233445566778899aabbccddeeff";

    fn parse(arguments: &[&str]) -> Option<Failure> {
        LaunchArguments::parse(arguments.iter().map(OsString::from)).err()
    }

    fn version() -> String {
        attachment::VERSION.to_string()
    }

    #[test]
    fn launch_arguments() {
        let mut arguments = LaunchArguments {
            parent: ProcessInstance { pid: NonZeroU32::new(4242).expect("a pid"), creation_filetime: u64::MAX },
            rendezvous: Secret::zeroed(),
        };
        arguments.rendezvous.bytes_mut().copy_from_slice(&[0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77,
            0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        let command = arguments.command();
        assert_eq!(command, format!("{} 4242 {} {TOKEN}", version(), u64::MAX));
        let parsed = LaunchArguments::parse(command.split(' ').map(OsString::from)).expect("parsed arguments");
        assert_eq!(parsed.parent, arguments.parent);
        assert_eq!(parsed.rendezvous.bytes(), arguments.rendezvous.bytes());

        let version = version();
        let other_version = (attachment::VERSION + 1).to_string();
        let upper = TOKEN.to_ascii_uppercase();
        let short = &TOKEN[..31];
        let long = format!("{TOKEN}0");
        let zero = "0".repeat(32);
        let rejected: [&[&str]; 14] = [
            &[&other_version, "4242", "1", TOKEN],
            &[&format!("0{version}"), "4242", "1", TOKEN],
            &[&version, "04242", "1", TOKEN],
            &[&version, "0", "1", TOKEN],
            &[&version, "4294967296", "1", TOKEN],
            &[&version, "+4242", "1", TOKEN],
            &[&version, "", "1", TOKEN],
            &[&version, "4242", "01", TOKEN],
            &[&version, "4242", "1", &upper],
            &[&version, "4242", "1", short],
            &[&version, "4242", "1", &long],
            &[&version, "4242", "1", TOKEN, "extra"],
            &[&version, "4242", "1", &zero],
            &[&version, "4242", "1"],
        ];
        for arguments in rejected {
            assert_eq!(parse(arguments), Some(Failure::Arguments), "{arguments:?}");
        }
        // An argument that is not valid Unicode is rejected, not replaced.
        let unpaired = OsString::from_wide(&[0xD800]);
        let arguments = [version.clone().into(), "4242".into(), "1".into(), unpaired];
        assert_eq!(LaunchArguments::parse(arguments.into_iter()).err(), Some(Failure::Arguments));
    }
}
