//! Joint compiler experiment only. No production archive or cache reader
//! recognizes this envelope. The caller supplies a fresh, complete capture.
use super::{ArchivedProgram, Capture, HashMap, NativeBody, VerifiedProgram};
use rkyv::util::AlignedVec;
use sha2::{Digest, Sha256};

const TAG: &[u8; 24] = b"coil.experimental.wait.1";

/// Never serialize this. A persisted digest would provide no provenance.
pub struct Receipt([u8; 32]);

pub struct Loaded {
    pub program: ArchivedProgram,
    pub bodies: Vec<NativeBody>,
    pub ids: HashMap<String, u32>,
}

/// Unsupported captures retain exactly the ordinary writer's output.
pub fn write(
    pipeline: &crate::Pipeline,
    constants: Vec<u64>,
    source: &[NativeBody],
) -> Result<(AlignedVec, Option<Receipt>), rkyv::rancor::Error> {
    let ids = pipeline.program_debug_full().fn_symbols.iter().map(|s| (s.name.clone(), s.body_id)).collect();
    let program = pipeline.archive(constants, |debug| super::super::encode(source, &ids, &debug.inline_scopes));
    let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&program)?;
    if !source.iter().any(|body| body.mir.wait_owners.is_some()) {
        return Ok((bytes, None));
    }
    let Some(payload) = Capture::issue(source, &ids, &bytes).and_then(|(_, manifest)| manifest.encode()) else {
        return Ok((bytes, None));
    };
    let mut envelope = AlignedVec::new();
    envelope.extend_from_slice(TAG);
    envelope.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    envelope.extend_from_slice(&bytes);
    envelope.extend_from_slice(&payload);
    let receipt = Receipt(Sha256::digest(&envelope).into());
    Ok((envelope, Some(receipt)))
}

/// As with the ordinary reader the input must be aligned for rkyv.
/// A failed experimental load never retries the same bytes as legacy.
pub fn read(bytes: &[u8], receipt: Option<&Receipt>) -> Option<Loaded> {
    let Some(rest) = bytes.strip_prefix(TAG) else {
        let program = common::decode_archived_program(bytes).ok()?;
        let (bodies, ids) = super::super::decode(&program.native_mir).ok()?;
        return Some(Loaded { program, bodies, ids });
    };
    if receipt?.0 != <[u8; 32]>::from(Sha256::digest(bytes)) {
        return None;
    }
    let (size, rest) = rest.split_first_chunk::<8>()?;
    let (archive, payload) = rest.split_at_checked(usize::try_from(u64::from_le_bytes(*size)).ok()?)?;
    let verified = VerifiedProgram::verify(common::decode_archived_program(archive).ok()?)?;
    let records = verified.check_records(payload)?;
    let VerifiedProgram { program, mut bodies, ids } = verified;
    super::install(&mut bodies, records);
    Some(Loaded { program, bodies, ids })
}
