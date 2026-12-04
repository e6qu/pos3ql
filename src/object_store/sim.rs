//! A virtual namespace: a deterministic, in-process object store standing in
//! for the provider-neutral [`crate::object_store::Client`] — the storage
//! VOPR's seam.
//!
//! `object_store = sim` routes every object operation here instead of a socket. The
//! namespace is plain memory shared by every client opened on the same name,
//! matching the separate request clients that use one real bucket, and
//! every fault it injects is drawn from a PCG stream, so a failing run
//! reproduces exactly from its seed. The faults are the ones a real bucket
//! serves up: transient request failures, the ambiguous PUT that landed but
//! whose response was lost, a flipped bit on the wire, and an outage that
//! starts mid-operation-sequence and never ends — the simulator's stand-in
//! for a crash, since everything after it is what a restarted process would
//! find.
//!
//! The namespace also *watches*: an unconditional overwrite that changes an
//! existing object's bytes is recorded, because the engine's key discipline
//! forbids it — blocks are content-addressed (a rewrite is byte-identical
//! by construction), the manifest moves only by compare-and-swap, and a WAL
//! segment may only *grow*: its key is the batch's first LSN, and when an
//! upload fails the batch marker is retained, so the retry carries the old
//! bytes plus newly committed ones — the old object must be a prefix of
//! the new. A recorded blind overwrite is a failed invariant, not a logged
//! curiosity.
//!
//! This module allocates freely (a growing map of objects is the point);
//! it exists for simulation tests, and `main` refuses `object_store = sim`.

use {
    crate::mem::mutex::Mutex, crate::mem::mutex::MutexGuard, std::sync::Arc, std::sync::LockResult,
};

use crate::config::Config;
use crate::mem::budget::{Budget, BudgetError};
use crate::mem::buffer::FixedBuf;
use crate::prng::Pcg32;
use crate::stack_format;
use crate::util::StackStr;

use crate::object_store::{
    ByteRange, EntityTag, Error, GetResult, MAX_OBJECT_KEY_BYTES, Precondition,
};

/// Fault probabilities in parts per thousand, plus the outage schedule.
/// All zeros (the default) is a perfectly healthy namespace.
#[derive(Debug, Clone, Default)]
pub(crate) struct FaultPlan {
    /// Every operation whose index is at or past this fails with an I/O
    /// error: an outage, and — because nothing after it succeeds — the
    /// simulator's crash point.
    pub(crate) fail_from_op: Option<u64>,
    /// A request that fails cleanly: nothing applied.
    pub(crate) transient_per_mille: u32,
    /// A PUT that applies but whose response is lost — the caller sees an
    /// I/O error and cannot know the object landed.
    pub(crate) ambiguous_put_per_mille: u32,
    /// Lose only conditional PUT responses, keeping immutable data uploads healthy.
    pub(crate) ambiguous_conditional_put_per_mille: u32,
    /// One bit of a GET body flipped in flight (the stored object stays
    /// intact). A reader that believes the bytes has no integrity checking.
    pub(crate) rot_per_mille: u32,
}

struct StoredObject {
    key: String,
    bytes: Vec<u8>,
    etag: u64,
}

/// The shared namespace state. One per name, held behind `Arc<Mutex<..>>` by
/// every [`SimClient`] opened on it and by the test harness steering faults.
pub(crate) struct SimNamespace {
    /// Sorted by key, matching S3's lexicographic listing order.
    objects: Vec<StoredObject>,
    next_etag: u64,
    /// Operations served so far — the clock `fail_from_op` is measured on.
    pub(crate) op_count: u64,
    /// Successful LIST requests, exposed so pacing regressions can assert
    /// that a staged namespace scan is retained across dispatch beats.
    #[cfg(test)]
    pub(crate) list_count: u64,
    pub(crate) faults: FaultPlan,
    rng: Pcg32,
    /// Keys whose bytes an unconditional PUT changed — see the module doc.
    pub(crate) blind_overwrites: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct SimNamespaceHandle(Arc<Mutex<SimNamespace>>);

impl SimNamespaceHandle {
    fn new(seed: u64) -> Self {
        Self(Arc::new(Mutex::new(SimNamespace::new(seed))))
    }

    #[cfg(test)]
    pub(crate) fn borrow(&self) -> MutexGuard<'_, SimNamespace> {
        self.0.lock().expect("simulated namespace lock poisoned")
    }

    #[cfg(test)]
    pub(crate) fn borrow_mut(&self) -> MutexGuard<'_, SimNamespace> {
        self.borrow()
    }

    pub(crate) fn lock(&self) -> LockResult<MutexGuard<'_, SimNamespace>> {
        self.0.lock()
    }
}

impl SimNamespace {
    fn new(seed: u64) -> Self {
        Self {
            objects: Vec::new(),
            next_etag: 1,
            op_count: 0,
            #[cfg(test)]
            list_count: 0,
            faults: FaultPlan::default(),
            rng: Pcg32::new(seed, 0x0b1e_c757), // object-store stream
            blind_overwrites: Vec::new(),
        }
    }

    /// Test-only observability: the simulator asserts a cold start had
    /// something to come back from.
    #[cfg(test)]
    pub(crate) fn object_count(&self) -> usize {
        self.objects.len()
    }

    #[cfg(test)]
    pub(crate) fn object_keys(&self, prefix: &str) -> Vec<String> {
        self.objects
            .iter()
            .filter(|object| object.key.as_str().starts_with(prefix))
            .map(|object| object.key.as_str().to_owned())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn object_bytes(&self, key: &str) -> Option<&[u8]> {
        self.find(key)
            .ok()
            .map(|at| self.objects[at].bytes.as_slice())
    }

    #[cfg(test)]
    pub(crate) fn keys(&self) -> impl Iterator<Item = &str> {
        self.objects.iter().map(|object| object.key.as_str())
    }

    /// Damages a stored object in place, as bit rot or an operator would:
    /// the key and ETag stay the same.
    #[cfg(test)]
    pub(crate) fn overwrite_bytes(&mut self, key: &str, bytes: &[u8]) {
        let at = self.find(key).expect("overwritten object exists");
        self.objects[at].bytes = bytes.to_vec();
    }

    fn find(&self, key: &str) -> Result<usize, usize> {
        self.objects.binary_search_by(|o| o.key.as_str().cmp(key))
    }

    /// Rolls one fault die. `per_mille` of 0 never fires.
    fn roll(&mut self, per_mille: u32) -> bool {
        per_mille > 0 && self.rng.next_bounded(1000) < per_mille
    }

    /// The per-operation gate: counts the operation and reports whether the
    /// outage window has swallowed it.
    fn operation_gate(&mut self) -> Result<(), Error> {
        let index = self.op_count;
        self.op_count += 1;
        if self.faults.fail_from_op.is_some_and(|from| index >= from) {
            return Err(io_fault("simulated outage"));
        }
        if self.roll(self.faults.transient_per_mille) {
            return Err(io_fault("simulated transient failure"));
        }
        Ok(())
    }
}

fn io_fault(detail: &str) -> Error {
    Error::Io {
        context: "virtual namespace",
        kind: std::io::ErrorKind::ConnectionReset,
        detail: stack_format!(160, "{detail}"),
    }
}

fn entity_tag(etag: u64) -> EntityTag {
    EntityTag::parse(stack_format!(80, "\"sim-{etag:016x}\"").as_str())
        .expect("simulated ETag has portable syntax")
}

/// One namespace per process-wide name. Tests name namespaces uniquely, so
/// incarnations of the same engine find the same namespace across restarts,
/// cold starts, and ownership transfers while tests stay isolated.
static NAMESPACES: Mutex<Vec<(String, SimNamespaceHandle)>> = Mutex::new(Vec::new());

/// Opens (or creates) the named namespace. The harness opens it first to hold
/// the fault-steering handle; the engine's clients then share it.
pub(crate) fn open_namespace(name: &str, seed: u64) -> SimNamespaceHandle {
    let mut namespaces = NAMESPACES
        .lock()
        .expect("simulated namespace registry lock poisoned");
    if let Some((_, namespace)) = namespaces.iter().find(|(n, _)| n == name) {
        return namespace.clone();
    }
    let namespace = SimNamespaceHandle::new(seed);
    namespaces.push((name.to_string(), namespace.clone()));
    namespace
}

/// Drops the named namespace, so a harness can start a world from nothing.
#[cfg(test)]
pub(crate) fn drop_namespace(name: &str) {
    NAMESPACES
        .lock()
        .expect("simulated namespace registry lock poisoned")
        .retain(|(n, _)| n != name);
}

/// The client half: what [`crate::object_store::Client::Simulator`] holds.
/// Mirrors the
/// real client's observable semantics — the fixed response buffer (and its
/// `ResponseTooLarge`), inclusive ranges with 416 past the end, 404/412
/// statuses, DELETE of a missing key succeeding, LIST in key order with the
/// configured key prefix stripped.
pub(crate) struct SimClient {
    namespace: SimNamespaceHandle,
    key_prefix: String,
    body: FixedBuf,
}

impl SimClient {
    pub(crate) fn new(config: &Config, budget: &mut Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            namespace: open_namespace(&config.object_store_bucket, 0),
            key_prefix: config.object_store_prefix.clone(),
            body: FixedBuf::new(
                budget,
                "object_store_response",
                config.object_store_response_bytes,
            )?,
        })
    }

    fn full_key(&self, key: &str) -> Result<StackStr<MAX_OBJECT_KEY_BYTES>, Error> {
        use core::fmt::Write;

        let mut full = StackStr::new();
        let _ = full.write_str(&self.key_prefix);
        let _ = full.write_str(key);
        if full.is_truncated() {
            return Err(Error::Protocol("object key exceeds S3 key limit"));
        }
        Ok(full)
    }

    pub(crate) fn put(
        &mut self,
        key: &str,
        body: &[u8],
        precondition: Precondition,
    ) -> Result<EntityTag, Error> {
        let full = self.full_key(key)?;
        let mut bucket = self
            .namespace
            .lock()
            .expect("simulated namespace lock poisoned");
        bucket.operation_gate()?;
        let position = bucket.find(full.as_str());
        match (&precondition, &position) {
            (Precondition::IfNoneMatchAny, Ok(_)) => {
                return Err(status(412, "precondition failed: object exists"));
            }
            (Precondition::IfMatch(expected), Ok(at)) => {
                if entity_tag(bucket.objects[*at].etag) != **expected {
                    return Err(status(412, "precondition failed: etag mismatch"));
                }
            }
            (Precondition::IfMatch(_), Err(_)) => {
                return Err(status(412, "precondition failed: no such object"));
            }
            _ => {}
        }
        if let (Precondition::None, Ok(at)) = (&precondition, &position) {
            let old = bucket.objects[*at].bytes.as_slice();
            let segment_growth =
                key.starts_with("wal/") && body.len() > old.len() && body.starts_with(old);
            if old != body && !segment_growth {
                bucket.blind_overwrites.push(full.as_str().to_string());
            }
        }
        let etag = bucket.next_etag;
        bucket.next_etag += 1;
        match position {
            Ok(at) => {
                bucket.objects[at].bytes = body.to_vec();
                bucket.objects[at].etag = etag;
            }
            Err(at) => bucket.objects.insert(
                at,
                StoredObject {
                    key: full.as_str().to_string(),
                    bytes: body.to_vec(),
                    etag,
                },
            ),
        }
        let ambiguous_per_mille = bucket.faults.ambiguous_put_per_mille;
        let conditional_per_mille = bucket.faults.ambiguous_conditional_put_per_mille;
        let conditional_response_lost = conditional_per_mille != 0
            && !matches!(precondition, Precondition::None)
            && bucket.roll(conditional_per_mille);
        if bucket.roll(ambiguous_per_mille) || conditional_response_lost {
            // Applied above — the response is what got lost.
            return Err(io_fault("simulated ambiguous PUT (applied, response lost)"));
        }
        Ok(entity_tag(etag))
    }

    pub(crate) fn get(&mut self, key: &str, range: Option<ByteRange>) -> Result<GetResult, Error> {
        let full = self.full_key(key)?;
        let mut bucket = self
            .namespace
            .lock()
            .expect("simulated namespace lock poisoned");
        bucket.operation_gate()?;
        let at = match bucket.find(full.as_str()) {
            Ok(at) => at,
            Err(_) => return Err(status(404, "no such object")),
        };
        let total = bucket.objects[at].bytes.len();
        let (from, to) = match range {
            None => (0usize, total),
            Some(range) => {
                let offset = range.first();
                let to = range.last();
                if offset >= total as u64 {
                    return Err(status(416, "range not satisfiable"));
                }
                (offset as usize, (to as usize + 1).min(total))
            }
        };
        let len = to - from;
        if len > self.body.capacity() {
            return Err(Error::ResponseTooLarge {
                content_length: len,
                capacity: self.body.capacity(),
            });
        }
        self.body.clear();
        assert!(
            self.body.append(&bucket.objects[at].bytes[from..to]),
            "capacity checked above"
        );
        let rot_per_mille = bucket.faults.rot_per_mille;
        if bucket.roll(rot_per_mille) && len > 0 {
            let bit = bucket.rng.next_bounded((len * 8) as u32) as usize;
            self.body.filled_mut()[bit / 8] ^= 1 << (bit % 8);
        }
        Ok(GetResult {
            len,
            etag: entity_tag(bucket.objects[at].etag),
        })
    }

    pub(crate) fn body_bytes(&self) -> &[u8] {
        self.body.readable()
    }

    pub(crate) fn response_capacity(&self) -> usize {
        self.body.capacity()
    }

    pub(crate) fn delete(&mut self, key: &str) -> Result<(), Error> {
        let full = self.full_key(key)?;
        let mut bucket = self
            .namespace
            .lock()
            .expect("simulated namespace lock poisoned");
        bucket.operation_gate()?;
        if let Ok(at) = bucket.find(full.as_str()) {
            bucket.objects.remove(at);
        }
        Ok(())
    }

    pub(crate) fn list(
        &mut self,
        prefix: &str,
        mut each: impl FnMut(&str),
    ) -> Result<usize, Error> {
        let full_prefix = self.full_key(prefix)?;
        let mut bucket = self
            .namespace
            .lock()
            .expect("simulated namespace lock poisoned");
        bucket.operation_gate()?;
        #[cfg(test)]
        {
            bucket.list_count += 1;
        }
        let mut count = 0usize;
        for object in &bucket.objects {
            if object.key.starts_with(full_prefix.as_str()) {
                each(&object.key[self.key_prefix.len()..]);
                count += 1;
            }
        }
        Ok(count)
    }

    pub(crate) fn list_batch(
        &mut self,
        prefix: &str,
        after: &str,
        limit: usize,
        mut each: impl FnMut(&str),
    ) -> Result<usize, Error> {
        if limit == 0 || (!after.is_empty() && !after.starts_with(prefix)) {
            return Err(Error::Protocol("invalid bounded list range"));
        }
        let full_prefix = self.full_key(prefix)?;
        let full_after = self.full_key(after)?;
        let mut bucket = self
            .namespace
            .lock()
            .expect("simulated namespace lock poisoned");
        bucket.operation_gate()?;
        #[cfg(test)]
        {
            bucket.list_count += 1;
        }
        let mut count = 0usize;
        for object in &bucket.objects {
            if object.key.starts_with(full_prefix.as_str())
                && object.key.as_str() > full_after.as_str()
                && count < limit
            {
                each(&object.key[self.key_prefix.len()..]);
                count += 1;
            }
        }
        Ok(count)
    }
}

fn status(code: u16, message: &str) -> Error {
    Error::Status {
        code,
        service_code: stack_format!(
            64,
            "{}",
            match code {
                404 => "NoSuchKey",
                412 => "PreconditionFailed",
                500 => "InternalError",
                _ => "",
            }
        ),
        message: stack_format!(256, "{message}"),
    }
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::*;

    fn client(name: &str) -> (SimClient, SimNamespaceHandle) {
        drop_namespace(name);
        let bucket = open_namespace(name, 7);
        let mut config = Config::default_dev();
        config.object_store_bucket = name.to_string();
        config.object_store_prefix = "p/".to_string();
        config.object_store_response_bytes = 64;
        let mut budget = Budget::new(1 << 20);
        (SimClient::new(&config, &mut budget).unwrap(), bucket)
    }

    #[test]
    fn namespace_identity_survives_a_thread_transfer() {
        let name = "sim-thread-transfer";
        drop_namespace(name);
        let first = open_namespace(name, 7);
        let second = std::thread::spawn(move || open_namespace(name, 11))
            .join()
            .expect("namespace worker completes");
        assert!(Arc::ptr_eq(&first.0, &second.0));
        drop_namespace(name);
    }

    #[test]
    fn round_trip_ranges_and_statuses() {
        let (mut c, _) = client("sim-rt");
        assert!(c.get("k", None).unwrap_err().is_not_found());
        let tag = c.put("k", b"hello world", Precondition::None).unwrap();
        let got = crate::mem::guard::forbid_alloc(|| c.get("k", None)).unwrap();
        assert_eq!(c.body_bytes(), b"hello world");
        assert_eq!(got.etag.as_str(), tag.as_str());
        // Inclusive range; a range past the end clamps; one starting past
        // the end is 416 (the WAL replay loop's terminator).
        c.get("k", Some(ByteRange::new(6, 100).unwrap())).unwrap();
        assert_eq!(c.body_bytes(), b"world");
        assert!(matches!(
            c.get("k", Some(ByteRange::new(11, 12).unwrap()))
                .unwrap_err(),
            Error::Status { code: 416, .. }
        ));
        // Oversized bodies refuse like the real client.
        let big = [0u8; 65];
        c.put("big", &big, Precondition::None).unwrap();
        assert!(matches!(
            c.get("big", None).unwrap_err(),
            Error::ResponseTooLarge { .. }
        ));
        c.delete("missing").unwrap();
    }

    #[test]
    fn compare_and_swap_semantics() {
        let (mut c, _) = client("sim-cas");
        let first = c.put("m", b"v1", Precondition::IfNoneMatchAny).unwrap();
        assert!(
            c.put("m", b"v2", Precondition::IfNoneMatchAny)
                .unwrap_err()
                .is_precondition_failed()
        );
        let second = c.put("m", b"v2", Precondition::IfMatch(&first)).unwrap();
        // The stale tag loses.
        assert!(
            c.put("m", b"v3", Precondition::IfMatch(&first))
                .unwrap_err()
                .is_precondition_failed()
        );
        c.put("m", b"v3", Precondition::IfMatch(&second)).unwrap();
        assert!(
            c.put("absent", b"x", Precondition::IfMatch(&second))
                .unwrap_err()
                .is_precondition_failed()
        );
    }

    #[test]
    fn blind_overwrite_is_recorded_but_identical_rewrite_is_not() {
        let (mut c, bucket) = client("sim-blind");
        c.put("b", b"same", Precondition::None).unwrap();
        c.put("b", b"same", Precondition::None).unwrap();
        assert!(bucket.borrow().blind_overwrites.is_empty());
        c.put("b", b"different", Precondition::None).unwrap();
        assert_eq!(bucket.borrow().blind_overwrites, vec!["p/b".to_string()]);
    }

    #[test]
    fn faults_fire_deterministically() {
        let (mut c, bucket) = client("sim-faults");
        c.put("k", b"payload", Precondition::None).unwrap();
        // Outage-from-op: everything past the mark fails.
        let mark = bucket.borrow().op_count;
        bucket.borrow_mut().faults.fail_from_op = Some(mark);
        assert!(matches!(c.get("k", None).unwrap_err(), Error::Io { .. }));
        assert!(matches!(
            c.put("k2", b"x", Precondition::None).unwrap_err(),
            Error::Io { .. }
        ));
        bucket.borrow_mut().faults.fail_from_op = None;
        // Ambiguous PUT: reported failed, actually applied.
        bucket.borrow_mut().faults.ambiguous_put_per_mille = 1000;
        assert!(matches!(
            c.put("amb", b"landed", Precondition::None).unwrap_err(),
            Error::Io { .. }
        ));
        bucket.borrow_mut().faults.ambiguous_put_per_mille = 0;
        c.get("amb", None).unwrap();
        assert_eq!(c.body_bytes(), b"landed");
        // Rot flips exactly one bit of the copy; the object stays intact.
        bucket.borrow_mut().faults.rot_per_mille = 1000;
        c.get("k", None).unwrap();
        let rotted = c.body_bytes().to_vec();
        assert_ne!(rotted, b"payload");
        let diff: u32 = rotted
            .iter()
            .zip(b"payload".iter())
            .map(|(a, b)| (a ^ b).count_ones())
            .sum();
        assert_eq!(diff, 1);
        bucket.borrow_mut().faults.rot_per_mille = 0;
        c.get("k", None).unwrap();
        assert_eq!(c.body_bytes(), b"payload");
    }

    #[test]
    fn list_strips_the_key_prefix_in_order() {
        let (mut c, _) = client("sim-list");
        c.put("wal/2", b"b", Precondition::None).unwrap();
        c.put("wal/1", b"a", Precondition::None).unwrap();
        c.put("blocks/x", b"c", Precondition::None).unwrap();
        let mut seen = Vec::new();
        let n = c.list("wal/", |k| seen.push(k.to_string())).unwrap();
        assert_eq!(n, 2);
        assert_eq!(seen, vec!["wal/1".to_string(), "wal/2".to_string()]);
    }
}
