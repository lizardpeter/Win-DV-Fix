//! The documents and postings of one index, in persistent maps.
//!
//! A clone of a [`NativeStore`] is a few reference counts: the copy and the original share every node, and a later change
//! to either copies only the nodes on its path. That is what lets each graph version carry its own frozen view of its
//! indexes (see [`super::indexer::Indexer`]): a reader scans the view of the version it runs on, a writer changes the
//! working copy, and neither ever waits for the other. Before, all versions shared one store, and a write could not commit
//! until every running reader of the graph had finished (2026-12-20: one endless read stopped the graph).

use std::{
    borrow::Borrow,
    collections::{BTreeSet, HashMap},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use imbl::{HashMap as PMap, OrdMap as POrdMap, OrdSet as POrdSet};
use parking_lot::RwLock;
use usearch::{Index as UsearchIndex, IndexOptions as UsearchOptions, MetricKind, ScalarKind};

use super::{Field, IndexType, soundex, stem, tokenize};
use crate::runtime::value::{Point, Value};

/// An index's fields by attribute.
pub(super) type Fields = HashMap<Arc<String>, Vec<Arc<Field>>>;

pub(super) struct NativeDocument {
    pub id: u64,
    pub edge: Option<(u64, u64, u64)>,
    /// by field name, at most one value for each; the names are the fields' own, shared
    pub values: Box<[(Arc<str>, Value)]>,
}

impl NativeDocument {
    pub fn value(&self, field: &str) -> Option<&Value> {
        self.values.iter().find(|(name, _)| &**name == field).map(|(_, v)| v)
    }

    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self
                .values
                .iter()
                .map(|(_, v)| std::mem::size_of::<(Arc<str>, Value)>() + v.heap_size())
                .sum::<usize>()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct NumericKey(u64);

impl NumericKey {
    fn from_f64(mut value: f64) -> Option<Self> {
        if value.is_nan() {
            return None;
        }
        if value == 0.0 {
            value = 0.0;
        }
        let bits = value.to_bits();
        Some(Self(if bits & (1u64 << 63) != 0 {
            !bits
        } else {
            bits ^ (1u64 << 63)
        }))
    }

    /// Only Bool/Int/Float are indexed numerically. Temporals are not: stored as
    /// their raw number they would match numeric queries (`n.v > 0` returned
    /// dates), and no index query is ever built for a temporal value — the scan
    /// ops refuse them (`can_utilize_index`), so a temporal predicate is answered
    /// by a label scan and its retained filter (upstream FalkorDB e203004).
    pub fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Bool(v) => Self::from_f64(f64::from(*v)),
            Value::Int(v) => Self::from_f64(*v as f64),
            Value::Float(v) => Self::from_f64(*v),
            _ => None,
        }
    }
}

/// A string value as a posting key: the value's own allocation, looked up by `&str`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct TextKey(Arc<String>);

impl Borrow<str> for TextKey {
    fn borrow(&self) -> &str {
        self.0.as_str()
    }
}

/// The entities under one key. Most keys (every id, most names) have exactly one, which needs no allocation.
#[derive(Clone, Debug)]
pub(super) enum Ids {
    One(u64),
    Many(POrdSet<u64>),
}

impl Ids {
    fn insert(&mut self, id: u64) {
        match self {
            Self::One(held) if *held == id => {}
            Self::One(held) => {
                let mut set = POrdSet::new();
                set.insert(*held);
                set.insert(id);
                *self = Self::Many(set);
            }
            Self::Many(set) => {
                set.insert(id);
            }
        }
    }

    /// Take `id` out; true when nothing is left under the key.
    fn remove(&mut self, id: u64) -> bool {
        match self {
            Self::One(held) => *held == id,
            Self::Many(set) => {
                set.remove(&id);
                if set.len() == 1
                    && let Some(&last) = set.get_min()
                {
                    *self = Self::One(last);
                    return false;
                }
                matches!(self, Self::Many(set) if set.is_empty())
            }
        }
    }

    fn extend_into(&self, out: &mut Vec<u64>) {
        match self {
            Self::One(id) => out.push(*id),
            Self::Many(set) => out.extend(set.iter().copied()),
        }
    }

    fn to_set(&self) -> BTreeSet<u64> {
        match self {
            Self::One(id) => BTreeSet::from([*id]),
            Self::Many(set) => set.iter().copied().collect(),
        }
    }
}

type NumericPostings = HashMap<Arc<str>, POrdMap<NumericKey, Ids>>;
type StringPostings = HashMap<Arc<str>, POrdMap<TextKey, Ids>>;

/// The HNSW graph behind a vector field. It cannot be copied cheaply, so all views share it, and each view knows which of
/// its entries are its own: a vector is never overwritten or taken out, it gets a new slot, and a search passes over the
/// slots the searching view does not hold. When most slots belong to no current document the graph is built again
/// ([`VectorState::compact`]); older views keep the one they have.
struct SharedVectors {
    index: UsearchIndex,
    next_slot: AtomicU64,
}

#[derive(Clone)]
pub(super) struct VectorState {
    shared: Arc<RwLock<SharedVectors>>,
    pub dimensions: usize,
    slot_of: PMap<u64, u64>,
    id_at: PMap<u64, u64>,
}

impl VectorState {
    fn new(field: &Field) -> Result<Self, String> {
        let options = field
            .vector_options()
            .ok_or_else(|| "vector field is missing options".to_string())?;
        let dimensions = usize::try_from(options.dimension)
            .map_err(|_| format!("invalid vector dimension {}", options.dimension))?;
        if dimensions == 0 {
            return Err("vector dimension must be greater than zero".to_string());
        }

        let metric = match options.similarity_function.as_deref().unwrap_or("euclidean") {
            "euclidean" => MetricKind::L2sq,
            "cosine" => MetricKind::Cos,
            "ip" => MetricKind::IP,
            other => return Err(format!("unsupported vector similarity function: {other}")),
        };

        let config = UsearchOptions {
            dimensions,
            metric,
            quantization: ScalarKind::F32,
            connectivity: options.m.unwrap_or(16),
            expansion_add: options.ef_construction.unwrap_or(200),
            expansion_search: options.ef_runtime.unwrap_or(10),
            multi: false,
        };
        let index = UsearchIndex::new(&config)
            .map_err(|e| format!("create HNSW vector index: {e}"))?;
        index
            .reserve(1024)
            .map_err(|e| format!("reserve HNSW vector index: {e}"))?;

        Ok(Self {
            shared: Arc::new(RwLock::new(SharedVectors { index, next_slot: AtomicU64::new(0) })),
            dimensions,
            slot_of: PMap::new(),
            id_at: PMap::new(),
        })
    }

    pub fn len(&self) -> usize {
        self.slot_of.len()
    }

    fn upsert(&mut self, id: u64, vector: &[f32]) -> Result<(), String> {
        if vector.len() != self.dimensions {
            return Err(format!(
                "vector dimension mismatch, expected {} but got {}",
                self.dimensions,
                vector.len()
            ));
        }
        self.remove(id);
        let slot = {
            // held for one insertion; a search holds the shared side for one search
            let shared = self.shared.write();
            if shared.index.size().saturating_add(1) > shared.index.capacity() {
                let next = shared.index.capacity().max(1024).saturating_mul(2);
                shared
                    .index
                    .reserve(next)
                    .map_err(|e| format!("grow HNSW vector index to {next}: {e}"))?;
            }
            // shared by every view, so a slot given out in a write that was rolled back is never given out again
            let slot = shared.next_slot.fetch_add(1, Ordering::Relaxed);
            shared
                .index
                .add(slot, vector)
                .map_err(|e| format!("add HNSW vector {id}: {e}"))?;
            slot
        };
        self.slot_of.insert(id, slot);
        self.id_at.insert(slot, id);
        Ok(())
    }

    fn remove(&mut self, id: u64) {
        if let Some(slot) = self.slot_of.remove(&id) {
            self.id_at.remove(&slot);
        }
    }

    /// True when the slots no current document holds outnumber those one does (and there are enough to matter).
    fn mostly_dead(&self) -> bool {
        let dead = self.shared.read().index.size().saturating_sub(self.len());
        dead > 1024 && dead > self.len()
    }

    /// The ids of up to `k` nearest vectors of this view.
    pub fn search(&self, vector: &[f32], k: usize) -> Result<Vec<u64>, String> {
        let k = k.min(self.len());
        if k == 0 {
            return Ok(Vec::new());
        }
        let shared = self.shared.read();
        let found = if shared.index.size() == self.len() {
            shared.index.search(vector, k)
        } else {
            shared.index.filtered_search(vector, k, |slot| self.id_at.contains_key(&slot))
        }
        .map_err(|e| e.to_string())?;
        Ok(found.keys.iter().filter_map(|slot| self.id_at.get(slot).copied()).collect())
    }
}

#[derive(Default, Clone)]
pub(super) struct NativeStore {
    pub docs: PMap<u64, Arc<NativeDocument>>,
    pub scalar_numeric: NumericPostings,
    pub scalar_string: StringPostings,
    pub array_numeric: NumericPostings,
    pub array_string: StringPostings,
    pub points: HashMap<Arc<str>, PMap<u64, Point>>,
    /// Key namespace is r:<token>, s:<stem>, or p:<soundex>.
    /// Values are per-document term scores precomputed at insert/update time.
    fulltext: PMap<Arc<str>, PMap<u64, f64>>,
    pub vectors: HashMap<Arc<str>, VectorState>,
    pub vector_errors: HashMap<Arc<str>, String>,
    /// what the documents take, kept as they come and go: counting them for every status page walked every document
    doc_bytes: usize,
}

impl NativeStore {
    pub const fn doc_bytes(&self) -> usize {
        self.doc_bytes
    }

    pub fn upsert(&mut self, document: NativeDocument, fields: &Fields) {
        self.remove(document.id, fields);
        self.index_document(&document, fields);
        self.doc_bytes += document.bytes();
        self.docs.insert(document.id, Arc::new(document));
        self.compact_vectors();
    }

    pub fn remove(&mut self, id: u64, fields: &Fields) {
        if let Some(document) = self.docs.remove(&id) {
            self.doc_bytes = self.doc_bytes.saturating_sub(document.bytes());
            self.unindex_document(&document, fields);
        }
    }

    pub fn rebuild(&mut self, fields: &Fields) {
        let docs = std::mem::take(&mut self.docs);
        *self = Self { docs, doc_bytes: self.doc_bytes, ..Self::default() };
        let docs: Vec<Arc<NativeDocument>> = self.docs.values().cloned().collect();
        for document in &docs {
            self.index_document(document, fields);
        }
    }

    /// Build a vector graph again once most of it belongs to no current document.
    fn compact_vectors(&mut self) {
        let due: Vec<Arc<str>> = self
            .vectors
            .iter()
            .filter(|(_, state)| state.mostly_dead())
            .map(|(name, _)| Arc::clone(name))
            .collect();
        for name in due {
            let Some(state) = self.vectors.get(&name) else { continue };
            let Ok(mut fresh) = state.empty_like() else { continue };
            let ids: Vec<u64> = state.slot_of.keys().copied().collect();
            let whole = ids.into_iter().all(|id| {
                match self.docs.get(&id).and_then(|d| d.value(&name)) {
                    Some(Value::VecF32(v)) => fresh.upsert(id, v.as_slice()).is_ok(),
                    _ => true,
                }
            });
            if whole {
                self.vectors.insert(name, fresh);
            }
        }
    }

    fn index_document(&mut self, document: &NativeDocument, fields: &Fields) {
        for field in fields.values().flatten() {
            let name = field.key();
            let Some(value) = document.value(name) else {
                continue;
            };

            match field.ty {
                IndexType::Range => self.index_range_value(name, document.id, value),
                IndexType::Fulltext => {
                    if let Value::String(text) = value {
                        self.index_fulltext_value(field, document.id, text);
                    }
                }
                IndexType::Vector => {
                    if let Value::VecF32(vector) = value {
                        if !self.vectors.contains_key(name) && !self.vector_errors.contains_key(name) {
                            match VectorState::new(field) {
                                Ok(state) => {
                                    self.vectors.insert(Arc::clone(name), state);
                                }
                                Err(err) => {
                                    self.vector_errors.insert(Arc::clone(name), err);
                                }
                            }
                        }
                        if let Some(state) = self.vectors.get_mut(name) {
                            // A vector of another dimension is skipped, as C and
                            // upstream (49f698d) do. Recording it as the field's
                            // error would make every later query on this vector
                            // index fail until the index is rebuilt.
                            if vector.len() != state.dimensions {
                                continue;
                            }
                            if let Err(err) = state.upsert(document.id, vector.as_slice()) {
                                self.vector_errors.insert(Arc::clone(name), err);
                            }
                        }
                    }
                }
            }
        }
    }

    fn unindex_document(&mut self, document: &NativeDocument, fields: &Fields) {
        for field in fields.values().flatten() {
            let name = field.key();
            let Some(value) = document.value(name) else {
                continue;
            };

            match field.ty {
                IndexType::Range => self.unindex_range_value(name, document.id, value),
                IndexType::Fulltext => {
                    if let Value::String(text) = value {
                        self.unindex_fulltext_value(field, document.id, text);
                    }
                }
                IndexType::Vector => {
                    if let Some(state) = self.vectors.get_mut(name) {
                        state.remove(document.id);
                    }
                }
            }
        }
    }

    fn index_range_value(&mut self, field: &Arc<str>, id: u64, value: &Value) {
        match value {
            Value::String(text) => insert_posting(&mut self.scalar_string, field, TextKey(Arc::clone(text)), id),
            Value::List(values) => {
                for item in values.iter() {
                    if let Value::String(text) = item {
                        insert_posting(&mut self.array_string, field, TextKey(Arc::clone(text)), id);
                    } else if let Some(key) = NumericKey::from_value(item) {
                        insert_posting(&mut self.array_numeric, field, key, id);
                    }
                }
            }
            Value::Point(point) => {
                self.points.entry(Arc::clone(field)).or_default().insert(id, point.clone());
            }
            _ => {
                if let Some(key) = NumericKey::from_value(value) {
                    insert_posting(&mut self.scalar_numeric, field, key, id);
                }
            }
        }
    }

    fn unindex_range_value(&mut self, field: &Arc<str>, id: u64, value: &Value) {
        match value {
            Value::String(text) => remove_posting(&mut self.scalar_string, field, text.as_str(), id),
            Value::List(values) => {
                for item in values.iter() {
                    if let Value::String(text) = item {
                        remove_posting(&mut self.array_string, field, text.as_str(), id);
                    } else if let Some(key) = NumericKey::from_value(item) {
                        remove_posting(&mut self.array_numeric, field, &key, id);
                    }
                }
            }
            Value::Point(_) => {
                if let Some(points) = self.points.get_mut(field) {
                    points.remove(&id);
                    if points.is_empty() {
                        self.points.remove(field);
                    }
                }
            }
            _ => {
                if let Some(key) = NumericKey::from_value(value) {
                    remove_posting(&mut self.scalar_numeric, field, &key, id);
                }
            }
        }
    }

    fn index_fulltext_value(&mut self, field: &Field, id: u64, text: &str) {
        let weight = field.options().and_then(|o| o.weight).unwrap_or(1.0);
        let mut scores: HashMap<String, f64> = HashMap::new();
        for token in tokenize(text) {
            *scores.entry(fulltext_key(field, &token)).or_default() += weight;
        }
        for (key, score) in scores {
            if let Some(posting) = self.fulltext.get_mut(key.as_str()) {
                *posting.entry(id).or_insert(0.0) += score;
            } else {
                self.fulltext.insert(key.into(), PMap::unit(id, score));
            }
        }
    }

    fn unindex_fulltext_value(&mut self, field: &Field, id: u64, text: &str) {
        let keys: BTreeSet<String> = tokenize(text).iter().map(|token| fulltext_key(field, token)).collect();
        for key in keys {
            if let Some(posting) = self.fulltext.get_mut(key.as_str()) {
                posting.remove(&id);
                if posting.is_empty() {
                    self.fulltext.remove(key.as_str());
                }
            }
        }
    }

    pub fn fulltext_term_scores(&self, term: &str) -> HashMap<u64, f64> {
        let keys = [
            format!("r:{term}"),
            format!("s:{}", stem(term)),
            format!("p:{}", soundex(term)),
        ];
        let mut scores = HashMap::new();
        for key in keys {
            if let Some(posting) = self.fulltext.get(key.as_str()) {
                for (&id, &score) in posting {
                    *scores.entry(id).or_insert(0.0) += score;
                }
            }
        }
        scores
    }
}

impl VectorState {
    /// An empty state with this one's settings.
    fn empty_like(&self) -> Result<Self, String> {
        let shared = self.shared.read();
        let config = UsearchOptions {
            dimensions: self.dimensions,
            metric: shared.index.metric_kind(),
            quantization: ScalarKind::F32,
            connectivity: shared.index.connectivity(),
            expansion_add: shared.index.expansion_add(),
            expansion_search: shared.index.expansion_search(),
            multi: false,
        };
        let index = UsearchIndex::new(&config).map_err(|e| e.to_string())?;
        index.reserve(self.len().max(1024)).map_err(|e| e.to_string())?;
        Ok(Self {
            shared: Arc::new(RwLock::new(SharedVectors { index, next_slot: AtomicU64::new(0) })),
            dimensions: self.dimensions,
            slot_of: PMap::new(),
            id_at: PMap::new(),
        })
    }
}

fn fulltext_key(field: &Field, token: &str) -> String {
    let opts = field.options();
    if opts.and_then(|o| o.phonetic.as_deref()).is_some_and(|p| !p.is_empty()) {
        format!("p:{}", soundex(token))
    } else if opts.and_then(|o| o.nostem).unwrap_or(false) {
        format!("r:{token}")
    } else {
        format!("s:{}", stem(token))
    }
}

pub(super) fn equal<K, Q>(
    index: &HashMap<Arc<str>, POrdMap<K, Ids>>,
    field: &str,
    key: &Q,
) -> BTreeSet<u64>
where
    K: Ord + Clone + Borrow<Q>,
    Q: Ord + ?Sized,
{
    index
        .get(field)
        .and_then(|values| values.get(key))
        .map(Ids::to_set)
        .unwrap_or_default()
}

fn bounds<'q, Q: ?Sized>(
    min: Option<&'q Q>,
    max: Option<&'q Q>,
    include_min: bool,
    include_max: bool,
) -> (std::ops::Bound<&'q Q>, std::ops::Bound<&'q Q>) {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    let end = |value: Option<&'q Q>, include| match value {
        Some(value) if include => Included(value),
        Some(value) => Excluded(value),
        None => Unbounded,
    };
    (end(min, include_min), end(max, include_max))
}

/// The entities of the first keys of a range, from its low end or its high end, up to and including the key that brings
/// their number to `enough`.
#[allow(clippy::too_many_arguments)]
pub(super) fn first_in_range(
    index: &StringPostings,
    field: &str,
    min: Option<&str>,
    max: Option<&str>,
    include_min: bool,
    include_max: bool,
    enough: usize,
    descending: bool,
) -> Vec<u64> {
    let mut ids = Vec::new();
    let Some(values) = index.get(field) else { return ids };
    let (lower, upper) = bounds(min, max, include_min, include_max);
    if enough == 0 || range_is_empty(&lower, &upper) {
        return ids;
    }
    let mut keys = values.range::<_, str>((lower, upper));
    while ids.len() < enough {
        let next = if descending { keys.next_back() } else { keys.next() };
        let Some((_, held)) = next else { break };
        held.extend_into(&mut ids);
    }
    ids
}

pub(super) fn range<K, Q>(
    index: &HashMap<Arc<str>, POrdMap<K, Ids>>,
    field: &str,
    min: Option<&Q>,
    max: Option<&Q>,
    include_min: bool,
    include_max: bool,
) -> BTreeSet<u64>
where
    K: Ord + Clone + Borrow<Q>,
    Q: Ord + ?Sized,
{
    let Some(values) = index.get(field) else {
        return BTreeSet::new();
    };
    let (lower, upper) = bounds(min, max, include_min, include_max);
    if range_is_empty(&lower, &upper) {
        return BTreeSet::new();
    }

    // gathered flat, then sorted once: inserting id by id into a tree set was most of the cost of a wide range
    let mut ids = Vec::new();
    for (_, held) in values.range::<_, Q>((lower, upper)) {
        held.extend_into(&mut ids);
    }
    ids.sort_unstable();
    ids.into_iter().collect()
}

/// True when no key can satisfy `(lower, upper)`.
///
/// Besides `min > max`, this covers `min == max` with either end excluded —
/// e.g. `n.x > 5 AND n.x < 5`, which `merge_range_queries` folds into one
/// range. Ordered maps panic on equal bounds when both are excluded, so
/// such a range must be answered here rather than passed through.
pub(super) fn range_is_empty<T: Ord>(
    lower: &std::ops::Bound<T>,
    upper: &std::ops::Bound<T>,
) -> bool {
    use std::ops::Bound::{Excluded, Included};
    match (lower, upper) {
        (Included(a), Included(b)) => a > b,
        (Included(a) | Excluded(a), Included(b) | Excluded(b)) => a >= b,
        _ => false,
    }
}

fn insert_posting<K: Ord + Clone>(
    index: &mut HashMap<Arc<str>, POrdMap<K, Ids>>,
    field: &Arc<str>,
    key: K,
    id: u64,
) {
    let values = index.entry(Arc::clone(field)).or_default();
    if let Some(ids) = values.get_mut(&key) {
        ids.insert(id);
    } else {
        values.insert(key, Ids::One(id));
    }
}

fn remove_posting<K, Q>(
    index: &mut HashMap<Arc<str>, POrdMap<K, Ids>>,
    field: &str,
    key: &Q,
    id: u64,
) where
    K: Ord + Clone + Borrow<Q>,
    Q: Ord + ?Sized,
{
    let Some(values) = index.get_mut(field) else { return };
    if values.get_mut(key).is_some_and(|ids| ids.remove(id)) {
        values.remove(key);
    }
    if values.is_empty() {
        index.remove(field);
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;

    use super::*;
    use crate::index::VectorIndexOptions;

    fn field(name: &str, ty: IndexType) -> Arc<Field> {
        Arc::new(if ty == IndexType::Vector {
            Field::new_with_vector_options(
                CString::new(name).unwrap(),
                ty,
                VectorIndexOptions { dimension: 2, similarity_function: Some("euclidean".into()), ..Default::default() },
            )
        } else {
            Field::new(CString::new(name).unwrap(), ty, None)
        })
    }

    fn fields() -> Fields {
        [("name", IndexType::Range), ("n", IndexType::Range), ("text", IndexType::Fulltext), ("v", IndexType::Vector)]
            .into_iter()
            .map(|(n, ty)| (Arc::new(n.to_string()), vec![field(n, ty)]))
            .collect()
    }

    fn doc(f: &Fields, id: u64, tag: u64) -> NativeDocument {
        let s = |t: String| Value::String(Arc::new(t));
        let values = [
            ("name", s(format!("k{}", tag % 7))),
            ("n", Value::Int((tag % 11) as i64)),
            ("text", s(format!("word{} shared", tag % 5))),
            ("v", Value::VecF32(Arc::new([tag as f32, (tag % 13) as f32].into_iter().collect()))),
        ]
        .into_iter()
        .map(|(n, v)| (Arc::clone(f[&Arc::new(n.to_string())][0].key()), v))
        .collect();
        NativeDocument { id, edge: None, values }
    }

    /// everything a query can see of a store
    fn answers(st: &NativeStore) -> String {
        let mut out = String::new();
        for k in 0..7 {
            out += &format!("{:?}", equal(&st.scalar_string, "name", format!("k{k}").as_str()));
        }
        for lo in 0..11 {
            let (a, b) = (NumericKey::from_value(&Value::Int(lo)).unwrap(), NumericKey::from_value(&Value::Int(lo + 3)).unwrap());
            out += &format!("{:?}", range(&st.scalar_numeric, "n", Some(&a), Some(&b), true, false));
        }
        out += &format!("{:?}", range::<_, str>(&st.scalar_string, "name", Some("k2"), None, false, false));
        for w in ["word1", "word4", "shared"] {
            let mut s: Vec<_> = st.fulltext_term_scores(w).into_iter().collect();
            s.sort_by_key(|x| x.0);
            out += &format!("{s:?}");
        }
        let mut near = st.vectors.get("v").map_or(vec![], |v| v.search(&[3.0, 3.0], st.docs.len()).unwrap());
        near.sort_unstable();
        out + &format!("{near:?} bytes {}", st.doc_bytes())
    }

    /// a store built directly from what should be in it
    fn built(f: &Fields, held: &std::collections::BTreeMap<u64, u64>) -> NativeStore {
        let mut st = NativeStore::default();
        for (&id, &tag) in held {
            st.upsert(doc(f, id, tag), f);
        }
        st
    }

    #[test]
    fn a_clone_keeps_what_it_held_while_the_original_changes() {
        let f = fields();
        let mut st = NativeStore::default();
        let mut held = std::collections::BTreeMap::new();
        let mut kept: Vec<(NativeStore, String)> = vec![];
        let mut x = 7u64;
        for step in 0..400 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let id = (x >> 33) % 60;
            if (x >> 20) % 4 == 0 {
                st.remove(id, &f);
                held.remove(&id);
            } else {
                st.upsert(doc(&f, id, step), &f);
                held.insert(id, step);
            }
            if step % 40 == 0 {
                kept.push((st.clone(), answers(&st)));
            }
        }
        assert_eq!(answers(&st), answers(&built(&f, &held)), "after the changes it answers as one built directly");
        for (i, (view, then)) in kept.iter().enumerate() {
            assert_eq!(&answers(view), then, "view {i} still answers as when it was taken");
        }
    }

    #[test]
    fn a_vector_graph_of_mostly_replaced_vectors_is_built_again() {
        let f = fields();
        let mut st = NativeStore::default();
        for round in 0..60 {
            for id in 0..50 {
                st.upsert(doc(&f, id, round * 50 + id), &f);
            }
        }
        let v = &st.vectors["v"];
        assert_eq!(v.len(), 50);
        assert!(v.shared.read().index.size() < 1200, "{} slots for 50 vectors", v.shared.read().index.size());
        let mut near = v.search(&[0.0, 0.0], 50).unwrap();
        near.sort_unstable();
        assert_eq!(near, (0..50).collect::<Vec<_>>(), "a search finds every current vector and no replaced one");
    }
}
