//! Lightweight statistical adaptive optimization engine (no AI models).
//!
//! Tracks:
//! - File access frequency and read latency
//! - File modification frequency
//! - Compression effectiveness by file type (extension)
//! - Physical recording operations and write amplification
//! - Fragmentation and reusable data patterns (dedup hit rate)
//!
//! All optimization decisions preserve exact, bit-perfect reconstruction.

use crate::{
    json::{parse_json, JsonValue},
    manifest::now_unix,
    Result,
};
use std::collections::BTreeMap;

/// Allocation zone preference chosen by the optimizer for a file's extent(s).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocationZone {
    /// Near inner LBAs (close to superblock/index) to minimize optical head seek latency.
    InnerLowSeek,
    /// Shared middle pool (first-fit / coalesced).
    StandardShared,
    /// Outer isolated region for frequently modified files to avoid perturbing cold rings.
    OuterMutableIsolated,
}

impl AllocationZone {
    pub fn as_str(self) -> &'static str {
        match self {
            AllocationZone::InnerLowSeek => "inner-low-seek",
            AllocationZone::StandardShared => "standard-shared",
            AllocationZone::OuterMutableIsolated => "outer-mutable-isolated",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct FileTelemetry {
    pub access_count: u64,
    pub modify_count: u64,
    pub last_access_ts: u64,
    pub last_modify_ts: u64,
    pub total_read_latency_us: u64,
    pub read_samples: u64,
}

impl FileTelemetry {
    pub fn avg_read_latency_us(&self) -> u64 {
        if self.read_samples == 0 {
            0
        } else {
            self.total_read_latency_us / self.read_samples
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert("access_count".into(), JsonValue::Uint(self.access_count));
        m.insert("modify_count".into(), JsonValue::Uint(self.modify_count));
        m.insert("last_access_ts".into(), JsonValue::Uint(self.last_access_ts));
        m.insert("last_modify_ts".into(), JsonValue::Uint(self.last_modify_ts));
        m.insert(
            "total_read_latency_us".into(),
            JsonValue::Uint(self.total_read_latency_us),
        );
        m.insert("read_samples".into(), JsonValue::Uint(self.read_samples));
        JsonValue::Object(m)
    }

    pub fn from_json(v: &JsonValue) -> Self {
        let u = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
        Self {
            access_count: u("access_count"),
            modify_count: u("modify_count"),
            last_access_ts: u("last_access_ts"),
            last_modify_ts: u("last_modify_ts"),
            total_read_latency_us: u("total_read_latency_us"),
            read_samples: u("read_samples"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TypeCompressionStats {
    pub samples: u64,
    pub total_input_bytes: u64,
    pub total_output_bytes: u64,
}

impl TypeCompressionStats {
    /// Output / Input ratio (e.g. 0.40 means 60% saved; 1.00 means incompressible).
    pub fn effective_ratio(&self) -> f64 {
        if self.total_input_bytes == 0 {
            1.0
        } else {
            self.total_output_bytes as f64 / self.total_input_bytes as f64
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert("samples".into(), JsonValue::Uint(self.samples));
        m.insert(
            "total_input_bytes".into(),
            JsonValue::Uint(self.total_input_bytes),
        );
        m.insert(
            "total_output_bytes".into(),
            JsonValue::Uint(self.total_output_bytes),
        );
        JsonValue::Object(m)
    }

    pub fn from_json(v: &JsonValue) -> Self {
        let u = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
        Self {
            samples: u("samples"),
            total_input_bytes: u("total_input_bytes"),
            total_output_bytes: u("total_output_bytes"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompactionAdvice {
    pub recommended: bool,
    pub fragmentation_ratio: f64,
    pub estimated_rewrite_bytes: u64,
    pub estimated_reclaimable_bytes: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct AdaptiveOptimizer {
    pub files: BTreeMap<String, FileTelemetry>,
    pub compression_by_ext: BTreeMap<String, TypeCompressionStats>,
    pub total_physical_write_ops: u64,
    pub total_physical_bytes_written: u64,
    pub total_logical_bytes_modified: u64,
    pub dedup_hits: u64,
    pub total_object_references: u64,
    pub last_fragmentation_ratio: f64,
}

impl AdaptiveOptimizer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_access(&mut self, vpath: &str, read_latency_us: u64) {
        let e = self.files.entry(vpath.to_string()).or_default();
        e.access_count += 1;
        e.last_access_ts = now_unix();
        e.total_read_latency_us += read_latency_us;
        e.read_samples += 1;
    }

    pub fn record_modify(&mut self, vpath: &str, logical_bytes: u64) {
        let e = self.files.entry(vpath.to_string()).or_default();
        e.modify_count += 1;
        e.last_modify_ts = now_unix();
        self.total_logical_bytes_modified += logical_bytes;
    }

    pub fn record_compression_sample(&mut self, vpath: &str, input_bytes: u64, output_bytes: u64) {
        if input_bytes == 0 {
            return;
        }
        let ext = ext_key(vpath);
        let s = self.compression_by_ext.entry(ext).or_default();
        s.samples += 1;
        s.total_input_bytes += input_bytes;
        s.total_output_bytes += output_bytes;
    }

    pub fn record_physical_commit(
        &mut self,
        write_ops: u64,
        physical_bytes: u64,
        dedup_hits: u64,
        total_refs: u64,
        fragmentation_ratio: f64,
    ) {
        self.total_physical_write_ops += write_ops;
        self.total_physical_bytes_written += physical_bytes;
        self.dedup_hits += dedup_hits;
        self.total_object_references += total_refs;
        self.last_fragmentation_ratio = fragmentation_ratio;
    }

    /// Choose an allocation zone based on observed access and modification patterns:
    /// - Frequently modified files (>= 3 edits and edits >= accesses) -> OuterMutableIsolated
    ///   to minimize rewriting and avoid fragmenting cold data.
    /// - Frequently accessed files (>= 3 reads) -> InnerLowSeek to minimize optical head seeks.
    /// - Otherwise -> StandardShared.
    pub fn choose_allocation_zone(&self, vpath: &str) -> AllocationZone {
        let Some(t) = self.files.get(vpath) else {
            return AllocationZone::StandardShared;
        };
        if t.modify_count >= 3 && t.modify_count >= t.access_count {
            AllocationZone::OuterMutableIsolated
        } else if t.access_count >= 3 {
            AllocationZone::InnerLowSeek
        } else {
            AllocationZone::StandardShared
        }
    }

    /// Decide whether a file type should bypass general-purpose compression and go directly
    /// to the Direct ring based on historical measured compression effectiveness.
    /// Always preserves exact bit-perfect reconstruction.
    pub fn prefer_direct_storage(&self, vpath: &str) -> bool {
        let ext = ext_key(vpath);
        if let Some(stats) = self.compression_by_ext.get(&ext) {
            if stats.samples >= 3 && stats.effective_ratio() > 0.97 {
                return true;
            }
        }
        false
    }

    /// Evaluate whether moving existing extents is justified by measured benefit vs.
    /// additional physical DVD-RW wear/recording cost.
    pub fn advise_compaction(
        &self,
        fragmentation_ratio: f64,
        allocated_bytes: u64,
        free_bytes: u64,
        free_fragments: usize,
    ) -> CompactionAdvice {
        // Never move existing data unless fragmentation is genuinely severe (>35% and >= 8 fragments)
        // AND the expected contiguous space gain justifies the rewrite cost.
        let recommended = fragmentation_ratio > 0.35 && free_fragments >= 8 && free_bytes > 0;
        let reason = if recommended {
            format!(
                "Fragmentation ({:.1}%, {free_fragments} free fragments) exceeds 35% threshold; compaction justified.",
                fragmentation_ratio * 100.0
            )
        } else {
            format!(
                "Compaction deferred (fragmentation {:.1}%, {free_fragments} free fragments) to avoid unnecessary optical rewrites.",
                fragmentation_ratio * 100.0
            )
        };
        CompactionAdvice {
            recommended,
            fragmentation_ratio,
            estimated_rewrite_bytes: allocated_bytes,
            estimated_reclaimable_bytes: free_bytes,
            reason,
        }
    }

    pub fn write_amplification(&self) -> f64 {
        if self.total_logical_bytes_modified == 0 {
            0.0
        } else {
            self.total_physical_bytes_written as f64 / self.total_logical_bytes_modified as f64
        }
    }

    pub fn dedup_hit_rate(&self) -> f64 {
        if self.total_object_references == 0 {
            0.0
        } else {
            self.dedup_hits as f64 / self.total_object_references as f64
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        let mut f_map = BTreeMap::new();
        for (k, v) in &self.files {
            f_map.insert(k.clone(), v.to_json());
        }
        m.insert("files".into(), JsonValue::Object(f_map));
        let mut c_map = BTreeMap::new();
        for (k, v) in &self.compression_by_ext {
            c_map.insert(k.clone(), v.to_json());
        }
        m.insert("compression_by_ext".into(), JsonValue::Object(c_map));
        m.insert(
            "total_physical_write_ops".into(),
            JsonValue::Uint(self.total_physical_write_ops),
        );
        m.insert(
            "total_physical_bytes_written".into(),
            JsonValue::Uint(self.total_physical_bytes_written),
        );
        m.insert(
            "total_logical_bytes_modified".into(),
            JsonValue::Uint(self.total_logical_bytes_modified),
        );
        m.insert("dedup_hits".into(), JsonValue::Uint(self.dedup_hits));
        m.insert(
            "total_object_references".into(),
            JsonValue::Uint(self.total_object_references),
        );
        m.insert(
            "last_fragmentation_ratio".into(),
            JsonValue::Float(self.last_fragmentation_ratio),
        );
        JsonValue::Object(m)
    }

    pub fn from_json(v: &JsonValue) -> Self {
        let mut files = BTreeMap::new();
        if let Some(obj) = v.get("files").and_then(|x| x.as_object()) {
            for (k, val) in obj {
                files.insert(k.clone(), FileTelemetry::from_json(val));
            }
        }
        let mut compression_by_ext = BTreeMap::new();
        if let Some(obj) = v.get("compression_by_ext").and_then(|x| x.as_object()) {
            for (k, val) in obj {
                compression_by_ext.insert(k.clone(), TypeCompressionStats::from_json(val));
            }
        }
        let u = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
        let last_fragmentation_ratio = match v.get("last_fragmentation_ratio") {
            Some(JsonValue::Float(f)) => *f,
            _ => 0.0,
        };
        Self {
            files,
            compression_by_ext,
            total_physical_write_ops: u("total_physical_write_ops"),
            total_physical_bytes_written: u("total_physical_bytes_written"),
            total_logical_bytes_modified: u("total_logical_bytes_modified"),
            dedup_hits: u("dedup_hits"),
            total_object_references: u("total_object_references"),
            last_fragmentation_ratio,
        }
    }

    pub fn from_json_str(s: &str) -> Result<Self> {
        let v = parse_json(s).map_err(|e| format!("Invalid optimizer telemetry JSON: {e}"))?;
        Ok(Self::from_json(&v))
    }
}

fn ext_key(vpath: &str) -> String {
    std::path::Path::new(vpath)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "(none)".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optimizer_policies_adapt_from_telemetry() {
        let mut opt = AdaptiveOptimizer::new();
        for _ in 0..4 {
            opt.record_access("Documents/index.pdf", 2500);
        }
        assert_eq!(
            opt.choose_allocation_zone("Documents/index.pdf"),
            AllocationZone::InnerLowSeek
        );

        for _ in 0..4 {
            opt.record_modify("Projects/live.log", 4096);
        }
        assert_eq!(
            opt.choose_allocation_zone("Projects/live.log"),
            AllocationZone::OuterMutableIsolated
        );

        for _ in 0..3 {
            opt.record_compression_sample("Videos/a.custombin", 10000, 9950);
        }
        assert!(opt.prefer_direct_storage("Videos/b.custombin"));
    }
}
