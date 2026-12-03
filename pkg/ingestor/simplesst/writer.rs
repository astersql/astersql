// Copyright 2026 AsterSQL.

// 多文件排序 SST Writer：缓冲、去重、写出数据/统计/冲突文件。
//
// 对应 Go `writer.go`：按内存上限批次排序后写入对象存储；支持 Ignore/Record/
// Remove/Error 重复键策略，并收集 `MultipleFilesStat` 供后续 merge-sort 决策。
// SST：Sorted String Table；ingest：跳过常规写路径直接导入存储引擎。

use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use astersql_lightning_membuf::{Buffer, NewPool, WithBlockNum, WithBlockSize};

use crate::codec::{RangeProperty, encode_multi_props};
use crate::file::{DUP_SUFFIX, KeyValueStore, LengthBytes, STAT_SUFFIX, encode_kv, encode_to_buf};
use crate::util::{Endpoint, EndpointTp, get_max_overlapping};
use crate::{Error, MemoryStorage, Result};

/// Sink for real object stores. The writer only needs whole-file writes;
/// callers retain ownership of the store and its close lifecycle.
pub trait WriterSink: Send + Sync {
    fn write_file(&self, path: &str, data: &[u8]) -> std::result::Result<(), String>;
}

enum WriterStorage {
    Memory(MemoryStorage),
    External(Arc<dyn WriterSink>),
}

impl WriterStorage {
    fn write(&self, path: &str, data: &[u8]) -> Result<()> {
        match self {
            Self::Memory(storage) => storage.write(path, data.to_vec()),
            Self::External(sink) => sink
                .write_file(path, data)
                .map_err(|error| Error::Io(std::io::ErrorKind::Other, error)),
        }
    }
}

/// 每组多文件统计最多收录的文件对数。
pub static MultiFileStatNum: AtomicUsize = AtomicUsize::new(500);
/// 按累计字节数切分范围属性的默认阈值（1 MiB）。
pub const DefaultPropSizeDist: u64 = 1024 * 1024;
/// 按 key 数切分范围属性的默认阈值。
pub const DefaultPropKeysDist: u64 = 8 * 1024;
/// merge-sort 文件数步长上限。
pub const MaxMergeSortFileCountStep: usize = 4000;
/// 单个 merge 子任务目标文件数上限。
pub const MergeSortMaxSubtaskTargetFiles: usize = 16;
/// 上传分片最小大小（5 MiB，对齐常见对象存储限制）。
pub const MinUploadPartSize: i64 = 5 * 1024 * 1024;
/// Writer 默认内存缓冲上限（256 MiB）。
pub const DefaultMemSizeLimit: u64 = 256 * 1024 * 1024;
/// 默认块大小（16 MiB）。
pub const DefaultBlockSize: usize = 16 * 1024 * 1024;
/// merge-sort 区间重叠阈值全局上限。
pub const MAX_MERGE_SORT_OVERLAP_THRESHOLD: i64 = 4000;
/// 单个对象写入失败时的最大尝试次数。
const FLUSH_KVS_RETRY_TIMES: usize = 3;

/// 按并发度计算调整值：`250 * concurrency`，再截断到对应上限。
pub fn common_get_adjust_count(overlap: bool, concurrency: i32) -> i64 {
    let concurrency = concurrency.max(1) as i64;
    let maximum = if overlap {
        MAX_MERGE_SORT_OVERLAP_THRESHOLD
    } else {
        MaxMergeSortFileCountStep as i64
    };
    (250 * concurrency).min(maximum)
}
/// 低并发机器上降低 merge-sort 重叠阈值。
pub fn GetAdjustedMergeSortOverlapThreshold(concurrency: i32) -> i64 {
    common_get_adjust_count(true, concurrency)
}
/// 按并发度调整后的文件数步长。
pub fn GetAdjustedMergeSortFileCountStep(concurrency: i32) -> usize {
    common_get_adjust_count(false, concurrency) as usize
}
/// 对齐缓冲大小；对齐浪费超过 10% 时直接用可用总量，避免 OOM。
pub fn GetAdjustedBlockSize(total: u64, default_size: usize) -> usize {
    if total == 0 {
        return default_size;
    }
    let block = default_size as u64;
    let aligned = total.div_ceil(block) * block;
    if aligned as f64 / total as f64 > 1.1 {
        total as usize
    } else {
        default_size
    }
}

#[derive(Clone, Debug)]
/// 按字节数或 key 数切分并收集 `RangeProperty`。
pub struct RangePropertiesCollector {
    props: Vec<RangeProperty>,
    curr_prop: RangeProperty,
    prop_size_dist: u64,
    prop_keys_dist: u64,
}

impl RangePropertiesCollector {
    /// 构造空收集器，使用给定的大小/键数切分距离。
    pub fn new(size_distance: u64, keys_distance: u64) -> Self {
        Self {
            props: Vec::new(),
            curr_prop: RangeProperty::default(),
            prop_size_dist: size_distance,
            prop_keys_dist: keys_distance,
        }
    }
    /// 只读当前正在累计的属性。
    pub fn curr_prop(&self) -> &RangeProperty {
        &self.curr_prop
    }
    /// 可变借用当前属性（如对齐新块 offset）。
    pub fn curr_prop_mut(&mut self) -> &mut RangeProperty {
        &mut self.curr_prop
    }
    /// 已完成的范围属性列表。
    pub fn properties(&self) -> &[RangeProperty] {
        &self.props
    }
    /// 接收已编码 KV 与写入后文件大小，更新当前范围；达阈值则封存并开新段。
    pub fn on_next_encoded_data(&mut self, data: &[u8], file_size: u64) -> Result<()> {
        if data.len() < 16 {
            return Err(Error::InvalidData("truncated encoded key/value".into()));
        }
        // 编码布局：`<key-len:8><val-len:8><key><value>`，大端长度。
        let key_len = u64::from_be_bytes(data[..8].try_into().unwrap()) as usize;
        if 16usize
            .checked_add(key_len)
            .is_none_or(|end| end > data.len())
        {
            return Err(Error::InvalidData("truncated key".into()));
        }
        let key = &data[16..16 + key_len];
        if self.curr_prop.FirstKey.is_empty() {
            self.curr_prop.FirstKey = key.to_vec();
        }
        self.curr_prop.LastKey = key.to_vec();
        // Size 不含两个长度头，与 Go 数据口径一致。
        self.curr_prop.Size = self
            .curr_prop
            .Size
            .checked_add((data.len() - 16) as u64)
            .ok_or_else(|| Error::InvalidData("property size overflow".into()))?;
        self.curr_prop.Keys += 1;
        if self.curr_prop.Size >= self.prop_size_dist || self.curr_prop.Keys >= self.prop_keys_dist
        {
            self.props.push(self.curr_prop.clone());
            // 新属性从当前文件尾开始。
            self.curr_prop = RangeProperty {
                Offset: file_size,
                ..RangeProperty::default()
            };
        }
        Ok(())
    }
    /// 文件结束时把未达阈值的最后一段属性并入结果。
    pub fn on_file_end(&mut self) {
        if self.curr_prop.Keys > 0 {
            self.props.push(self.curr_prop.clone());
            self.curr_prop.Keys = 0;
        }
    }
    /// 清空已完成属性与当前累计状态，以便复用。
    pub fn reset(&mut self) {
        self.props.clear();
        self.curr_prop = RangeProperty::default();
    }
    /// 编码为长度前缀的多属性字节流。
    pub fn encode(&self) -> Result<Vec<u8>> {
        encode_multi_props(&self.props)
    }
    /// Go 风格别名。
    pub fn CurrProp(&self) -> &RangeProperty {
        self.curr_prop()
    }
    /// Go 风格别名。
    pub fn Reset(&mut self) {
        self.reset()
    }
    /// Go 风格别名。
    pub fn Encode(&self) -> Result<Vec<u8>> {
        self.encode()
    }
}
/// Go 风格构造入口。
pub fn NewRangePropertiesCollector(
    size_distance: u64,
    keys_distance: u64,
) -> RangePropertiesCollector {
    RangePropertiesCollector::new(size_distance, keys_distance)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
/// 重复键处理策略。
pub enum DuplicateMode {
    #[default]
    /// 保留全部重复键（不主动去重）。
    Ignore,
    /// 保留每组前两条，其余写入冲突文件。
    Record,
    /// 丢弃整组重复键。
    Remove,
    /// 发现重复即返回错误。
    Error,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
/// 冲突（重复键）汇总：条数与冲突文件路径。
pub struct ConflictInfo {
    pub Count: u64,
    pub Files: Vec<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
/// 一组数据/统计文件对的范围与重叠统计。
pub struct MultipleFilesStat {
    pub MinKey: Vec<u8>,
    pub MaxKey: Vec<u8>,
    /// 每项为 `[data_path, stat_path]`。
    pub Filenames: Vec<[String; 2]>,
    /// 本组内文件键范围的最大重叠数。
    pub MaxOverlappingNum: i64,
}
impl MultipleFilesStat {
    /// 按 start 排序文件名，并计算组内最大重叠。
    pub fn build(&mut self, start_keys: &[Vec<u8>], end_keys: &[Vec<u8>]) -> Result<()> {
        if start_keys.len() != end_keys.len() || start_keys.len() != self.Filenames.len() {
            return Err(Error::InvalidData("file statistics length mismatch".into()));
        }
        if start_keys.is_empty() {
            return Ok(());
        }
        self.MinKey = start_keys.iter().min().unwrap().clone();
        self.MaxKey = end_keys.iter().max().unwrap().clone();
        // 按起始键排序文件对，便于后续 merge 决策。
        let mut order: Vec<usize> = (0..start_keys.len()).collect();
        order.sort_by(|a, b| start_keys[*a].cmp(&start_keys[*b]));
        self.Filenames = order
            .into_iter()
            .map(|index| self.Filenames[index].clone())
            .collect();
        let mut points = Vec::with_capacity(start_keys.len() * 2);
        for key in start_keys {
            points.push(Endpoint {
                Key: key.clone(),
                Tp: EndpointTp::InclusiveStart,
                Weight: 1,
            });
        }
        for key in end_keys {
            points.push(Endpoint {
                Key: key.clone(),
                Tp: EndpointTp::InclusiveEnd,
                Weight: 1,
            });
        }
        self.MaxOverlappingNum = get_max_overlapping(&mut points);
        Ok(())
    }
    /// Go 风格别名。
    pub fn Build(&mut self, start_keys: &[Vec<u8>], end_keys: &[Vec<u8>]) -> Result<()> {
        self.build(start_keys, end_keys)
    }
}
/// 跨多组统计文件的加权最大重叠（权重为组内 MaxOverlappingNum）。
pub fn GetMaxOverlappingTotal(stats: &[MultipleFilesStat]) -> i64 {
    let mut points = Vec::with_capacity(stats.len() * 2);
    for stat in stats {
        points.push(Endpoint {
            Key: stat.MinKey.clone(),
            Tp: EndpointTp::InclusiveStart,
            Weight: stat.MaxOverlappingNum,
        });
    }
    for stat in stats {
        points.push(Endpoint {
            Key: stat.MaxKey.clone(),
            Tp: EndpointTp::InclusiveEnd,
            Weight: stat.MaxOverlappingNum,
        });
    }
    get_max_overlapping(&mut points)
}

#[derive(Clone, Debug, Default)]
/// Writer 关闭后的不可变汇总；重复策略会影响 TotalSize/TotalCnt。
pub struct WriterSummary {
    pub WriterID: String,
    pub GroupOffset: i32,
    pub Seq: usize,
    pub Min: Vec<u8>,
    pub Max: Vec<u8>,
    pub TotalSize: u64,
    pub TotalCnt: u64,
    pub KVFileCount: usize,
    pub MultipleFilesStats: Vec<MultipleFilesStat>,
    pub ConflictInfo: ConflictInfo,
}

/// 关闭回调类型：接收最终汇总。
pub(crate) type CloseCallback = Arc<dyn Fn(&WriterSummary) + Send + Sync>;

#[derive(Clone)]
/// 构建 Writer / OneFileWriter 的共享配置。
pub struct WriterBuilder {
    group_offset: i32,
    memory_size_limit: u64,
    block_size: usize,
    prop_size_distance: u64,
    prop_keys_distance: u64,
    on_close: CloseCallback,
    on_duplicate: DuplicateMode,
    key_prefix: Vec<u8>,
}
impl Default for WriterBuilder {
    /// 与 Go NewWriterBuilder 对齐的默认配置。
    fn default() -> Self {
        Self {
            group_offset: 0,
            memory_size_limit: DefaultMemSizeLimit,
            block_size: DefaultBlockSize,
            prop_size_distance: DefaultPropSizeDist,
            prop_keys_distance: DefaultPropKeysDist,
            on_close: Arc::new(|_| {}),
            on_duplicate: DuplicateMode::Ignore,
            key_prefix: Vec::new(),
        }
    }
}
impl WriterBuilder {
    /// 使用默认配置构造 builder。
    pub fn new() -> Self {
        Self::default()
    }
    /// 设置内存缓冲上限。
    pub fn set_memory_size_limit(&mut self, size: u64) -> &mut Self {
        self.memory_size_limit = size;
        self
    }
    /// 设置按字节切分属性的距离。
    pub fn set_prop_size_distance(&mut self, distance: u64) -> &mut Self {
        self.prop_size_distance = distance;
        self
    }
    /// 设置按 key 数切分属性的距离。
    pub fn set_prop_keys_distance(&mut self, distance: u64) -> &mut Self {
        self.prop_keys_distance = distance;
        self
    }
    /// 设置块大小。
    pub fn set_block_size(&mut self, size: usize) -> &mut Self {
        self.block_size = size;
        self
    }
    /// 设置分组偏移，写入汇总供上层识别。
    pub fn set_group_offset(&mut self, offset: i32) -> &mut Self {
        self.group_offset = offset;
        self
    }
    /// 设置重复键策略。
    pub fn set_on_duplicate(&mut self, mode: DuplicateMode) -> &mut Self {
        self.on_duplicate = mode;
        self
    }
    /// EncodeKey of TiKV API V1 is identity; API V2 prepends its keyspace bytes.
    pub fn set_key_prefix(&mut self, prefix: Vec<u8>) -> &mut Self {
        self.key_prefix = prefix;
        self
    }
    /// 设置关闭回调。
    pub fn set_on_close<F>(&mut self, callback: F) -> &mut Self
    where
        F: Fn(&WriterSummary) + Send + Sync + 'static,
    {
        self.on_close = Arc::new(callback);
        self
    }
    /// 构建多文件排序 Writer。
    pub fn build(&self, storage: MemoryStorage, prefix: &str, writer_id: &str) -> Writer {
        Writer::new(WriterStorage::Memory(storage), prefix, writer_id, self)
    }
    /// Build a writer against a production object-store sink.
    pub fn build_with_sink(
        &self,
        sink: Arc<dyn WriterSink>,
        prefix: &str,
        writer_id: &str,
    ) -> Writer {
        Writer::new(WriterStorage::External(sink), prefix, writer_id, self)
    }
    /// 构建单文件 Writer（数据与统计各一个文件）。
    pub fn build_one_file(
        &self,
        storage: MemoryStorage,
        prefix: &str,
        writer_id: &str,
    ) -> crate::onefile_writer::OneFileWriter {
        crate::onefile_writer::OneFileWriter::new(storage, prefix, writer_id, self)
    }
    /// 导出配置元组供 Writer / OneFileWriter 构造使用。
    pub(crate) fn configuration(
        &self,
    ) -> (u64, usize, u64, u64, DuplicateMode, CloseCallback, i32) {
        (
            self.memory_size_limit,
            self.block_size,
            self.prop_size_distance,
            self.prop_keys_distance,
            self.on_duplicate,
            Arc::clone(&self.on_close),
            self.group_offset,
        )
    }
    /// Go 风格别名。
    pub fn SetMemorySizeLimit(&mut self, v: u64) -> &mut Self {
        self.set_memory_size_limit(v)
    }
    /// Go 风格别名。
    pub fn SetPropSizeDistance(&mut self, v: u64) -> &mut Self {
        self.set_prop_size_distance(v)
    }
    /// Go 风格别名。
    pub fn SetPropKeysDistance(&mut self, v: u64) -> &mut Self {
        self.set_prop_keys_distance(v)
    }
    /// Go 风格别名。
    pub fn SetBlockSize(&mut self, v: usize) -> &mut Self {
        self.set_block_size(v)
    }
    /// Go 风格别名。
    pub fn SetGroupOffset(&mut self, v: i32) -> &mut Self {
        self.set_group_offset(v)
    }
    /// Go 风格别名。
    pub fn SetOnDup(&mut self, v: DuplicateMode) -> &mut Self {
        self.set_on_duplicate(v)
    }
}
/// Go 风格构造入口。
pub fn NewWriterBuilder() -> WriterBuilder {
    WriterBuilder::new()
}

const KEY_HINT_BYTES: usize = 8;
const KV_HEADER_BYTES: usize = 2 * LengthBytes;

#[derive(Clone, Copy)]
#[repr(C, align(8))]
struct CondensedLocation {
    key_hint: u64,
    buf_index: i32,
    offset: i32,
}

struct RowBuffer {
    blocks: Buffer,
    // Negative block indices address records larger than the configured block size.
    oversized: Vec<Vec<u8>>,
}

impl RowBuffer {
    fn push(&mut self, size: usize, key: &[u8], value: &[u8]) -> Result<CondensedLocation> {
        let (bytes, location) = self.blocks.AllocBytesWithSliceLocation(size);
        let (buf_index, offset) = if let Some(bytes) = bytes {
            encode_to_buf(bytes, key, value)?;
            (location.BufIdx, location.Offset)
        } else {
            let index = i32::try_from(self.oversized.len())
                .map_err(|_| Error::InvalidData("too many oversized buffered records".into()))?;
            self.oversized.push(encode_kv(key, value)?);
            (!index, 0)
        };
        Ok(CondensedLocation {
            key_hint: 0,
            buf_index,
            offset,
        })
    }

    fn block_tail(&self, location: &CondensedLocation) -> &[u8] {
        if location.buf_index < 0 {
            &self.oversized[(!location.buf_index) as usize]
        } else {
            self.blocks
                .GetUnboundedSlice(location.buf_index, location.offset)
        }
    }

    fn key(&self, location: &CondensedLocation) -> &[u8] {
        let bytes = self.block_tail(location);
        &bytes[KV_HEADER_BYTES..key_end(bytes)]
    }

    fn encoded(&self, location: &CondensedLocation) -> &[u8] {
        let bytes = self.block_tail(location);
        let value_len = u64::from_be_bytes(bytes[LengthBytes..KV_HEADER_BYTES].try_into().unwrap());
        &bytes[..key_end(bytes) + value_len as usize]
    }

    fn reset(&mut self) {
        self.blocks.Reset();
        self.oversized.clear();
    }
}

fn key_end(bytes: &[u8]) -> usize {
    KV_HEADER_BYTES + u64::from_be_bytes(bytes[..LengthBytes].try_into().unwrap()) as usize
}

fn compare_key_suffixes(
    buffer: &RowBuffer,
    prefix_len: usize,
    left: &CondensedLocation,
    right: &CondensedLocation,
) -> Ordering {
    left.key_hint
        .cmp(&right.key_hint)
        .then_with(|| buffer.key(left)[prefix_len..].cmp(&buffer.key(right)[prefix_len..]))
}

/// 多文件排序写入器：内存缓冲，超限或关闭时排序写出。
pub struct Writer {
    storage: WriterStorage,
    writer_id: String,
    group_offset: i32,
    filename_prefix: String,
    random_state: u64,
    current_sequence: usize,
    memory_limit: u64,
    kv_buffer: RowBuffer,
    locations: Vec<CondensedLocation>,
    // The anchor points into the buffer and stays valid even when locations are sorted.
    common_prefix: Option<(CondensedLocation, usize)>,
    buffered_size: u64,
    property_size: u64,
    property_keys: u64,
    on_duplicate: DuplicateMode,
    on_close: CloseCallback,
    closed: bool,
    summary: WriterSummary,
    pending_min: Vec<Vec<u8>>,
    pending_max: Vec<Vec<u8>>,
    key_prefix: Vec<u8>,
}
impl Writer {
    /// 从 builder 配置与存储路径前缀构造 Writer。
    fn new(storage: WriterStorage, prefix: &str, writer_id: &str, builder: &WriterBuilder) -> Self {
        let (
            memory_limit,
            block_size,
            property_size,
            property_keys,
            on_duplicate,
            on_close,
            group_offset,
        ) = builder.configuration();
        let filename_prefix = join_path(prefix, writer_id);
        let block_size = block_size
            .min(usize::try_from(memory_limit).unwrap_or(usize::MAX))
            .min(i32::MAX as usize);
        let pool = NewPool(vec![WithBlockSize(block_size), WithBlockNum(0)]);
        Self {
            storage,
            writer_id: writer_id.into(),
            group_offset,
            random_state: get_hash(&filename_prefix),
            filename_prefix,
            current_sequence: 0,
            memory_limit,
            kv_buffer: RowBuffer {
                blocks: pool.NewBuffer(Vec::new()),
                oversized: Vec::new(),
            },
            locations: Vec::new(),
            common_prefix: None,
            buffered_size: 0,
            property_size,
            property_keys,
            on_duplicate,
            on_close,
            closed: false,
            summary: WriterSummary::default(),
            pending_min: Vec::new(),
            pending_max: Vec::new(),
            key_prefix: builder.key_prefix.clone(),
        }
    }
    /// 写入一行 KV；缓冲将超限时先 flush。
    pub fn write_row(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        if self.closed {
            return Err(Error::Closed);
        }
        let key = if self.key_prefix.is_empty() {
            Cow::Borrowed(key)
        } else {
            let mut encoded = Vec::with_capacity(self.key_prefix.len() + key.len());
            encoded.extend_from_slice(&self.key_prefix);
            encoded.extend_from_slice(key);
            Cow::Owned(encoded)
        };
        let encoded = KV_HEADER_BYTES
            .checked_add(key.len())
            .and_then(|n| n.checked_add(value.len()))
            .ok_or_else(|| Error::InvalidData("key/value length overflow".into()))?;
        if !self.locations.is_empty()
            && self.buffered_size.saturating_add(encoded as u64) > self.memory_limit
        {
            self.flush(false)?;
        }
        if encoded as u64 > self.memory_limit {
            return Err(Error::InvalidData(format!(
                "key/value pair exceeds writer memory limit: {encoded}"
            )));
        }
        let location = self.kv_buffer.push(encoded, &key, value)?;
        self.common_prefix = Some(match self.common_prefix {
            None => (location, key.len()),
            Some((anchor, _)) => {
                let len = self
                    .common_prefix()
                    .iter()
                    .zip(key.iter())
                    .take_while(|(left, right)| left == right)
                    .count();
                (anchor, len)
            }
        });
        self.locations.push(location);
        self.buffered_size += encoded as u64;
        Ok(())
    }

    fn common_prefix(&self) -> &[u8] {
        self.common_prefix.map_or(&[], |(anchor, len)| {
            if len == 0 {
                &[]
            } else {
                &self.kv_buffer.key(&anchor)[..len]
            }
        })
    }

    fn prefix_len(&self) -> usize {
        self.common_prefix.map_or(0, |(_, len)| len)
    }

    /// Equal-width suffixes that fit entirely in a hint can be compared in registers.
    fn update_key_hints(&mut self) -> bool {
        let prefix_len = self.prefix_len();
        let mut first_suffix_len = None;
        let mut exact = true;
        for location in &mut self.locations {
            let suffix = &self.kv_buffer.key(location)[prefix_len..];
            let first_len = *first_suffix_len.get_or_insert(suffix.len());
            exact &= suffix.len() == first_len && first_len <= KEY_HINT_BYTES;
            location.key_hint = if let Some(hint) = suffix.first_chunk::<KEY_HINT_BYTES>() {
                u64::from_be_bytes(*hint)
            } else {
                let mut hint = [0; KEY_HINT_BYTES];
                hint[..suffix.len()].copy_from_slice(suffix);
                u64::from_be_bytes(hint)
            };
        }
        exact
    }

    fn sort_kvs(&mut self) -> (bool, bool) {
        let exact = self.update_key_hints();
        let mut duplicate_found = false;
        let mut detect_duplicate = |order: Ordering| {
            duplicate_found |= order.is_eq();
            order
        };
        // Stable sorting preserves the existing Rust writer's order within duplicate groups.
        if exact {
            self.locations
                .sort_by(|left, right| detect_duplicate(left.key_hint.cmp(&right.key_hint)));
        } else {
            let prefix_len = self.prefix_len();
            let buffer = &self.kv_buffer;
            self.locations.sort_by(|left, right| {
                detect_duplicate(compare_key_suffixes(buffer, prefix_len, left, right))
            });
        }
        (exact, duplicate_found)
    }

    /// 排序当前批次、按策略处理重复键，并写出数据/统计/冲突文件。
    fn flush(&mut self, closing: bool) -> Result<()> {
        if self.locations.is_empty() {
            return Ok(());
        }
        let (exact, duplicate_found) = self.sort_kvs();
        let buffer = &self.kv_buffer;
        let prefix_len = self.prefix_len();
        let mut kept = Cow::Borrowed(self.locations.as_slice());
        let mut conflicts = Vec::new();
        if duplicate_found && self.on_duplicate != DuplicateMode::Ignore {
            let mut filtered = Vec::new();
            for group in self.locations.chunk_by(|left, right| {
                if exact {
                    left.key_hint == right.key_hint
                } else {
                    compare_key_suffixes(buffer, prefix_len, left, right).is_eq()
                }
            }) {
                if group.len() == 1 {
                    filtered.push(group[0]);
                } else {
                    match self.on_duplicate {
                        DuplicateMode::Record => {
                            filtered.extend_from_slice(&group[..2]);
                            conflicts.extend_from_slice(&group[2..]);
                        }
                        DuplicateMode::Remove => {}
                        DuplicateMode::Error => {
                            let bytes = buffer.encoded(&group[0]);
                            let key_end = key_end(bytes);
                            return Err(Error::DuplicateKey {
                                key: bytes[KV_HEADER_BYTES..key_end].to_vec(),
                                value: bytes[key_end..].to_vec(),
                            });
                        }
                        DuplicateMode::Ignore => unreachable!(),
                    }
                }
            }
            kept = Cow::Owned(filtered);
        }

        // Keep the original batch and paths available if any object write fails.
        let mut random_state = self.random_state;
        let sequence = self.current_sequence.to_string();
        let mut kv_files = None;
        if let (Some(first), Some(last)) = (kept.first(), kept.last()) {
            let prefix = rand_partitioned_prefix(&self.filename_prefix, &mut random_state);
            // 随机分区前缀分散对象 key，降低云存储限流。
            let data_path = join_path(&prefix, &sequence);
            let stat_path = join_path(&(prefix + STAT_SUFFIX), &sequence);
            let mut store = KeyValueStore::new(Some(RangePropertiesCollector::new(
                self.property_size,
                self.property_keys,
            )));
            for location in kept.iter() {
                store.add_encoded_data(buffer.encoded(location))?;
            }
            let (data, collector) = store.into_parts();
            write_object_with_retry(&self.storage, &data_path, &data)?;
            let stat_data = collector.unwrap().encode()?;
            write_object_with_retry(&self.storage, &stat_path, &stat_data)?;
            let min = buffer.key(first).to_vec();
            let max = buffer.key(last).to_vec();
            let raw_size = (data.len() - kept.len() * KV_HEADER_BYTES) as u64;
            kv_files = Some(([data_path, stat_path], min, max, raw_size));
        }
        let mut conflict_path = None;
        if !conflicts.is_empty() {
            let prefix =
                rand_partitioned_prefix(&self.filename_prefix, &mut random_state) + DUP_SUFFIX;
            let path = join_path(&prefix, &sequence);
            let mut data = Vec::new();
            for location in &conflicts {
                data.extend_from_slice(buffer.encoded(location));
            }
            write_object_with_retry(&self.storage, &path, &data)?;
            conflict_path = Some(path);
        }

        if let Some((files, min, max, raw_size)) = kv_files {
            self.summary.Min = if self.summary.Min.is_empty() || min < self.summary.Min {
                min.clone()
            } else {
                self.summary.Min.clone()
            };
            self.summary.Max = if self.summary.Max.is_empty() || max > self.summary.Max {
                max.clone()
            } else {
                self.summary.Max.clone()
            };
            self.summary.TotalCnt += kept.len() as u64;
            self.summary.TotalSize += raw_size;
            self.summary.KVFileCount += 1;
            if self
                .summary
                .MultipleFilesStats
                .last()
                .is_none_or(|s| s.Filenames.len() == MultiFileStatNum.load(AtomicOrdering::Acquire))
            {
                if let Some(last) = self.summary.MultipleFilesStats.last_mut() {
                    last.build(&self.pending_min, &self.pending_max)?;
                }
                self.pending_min.clear();
                self.pending_max.clear();
                self.summary
                    .MultipleFilesStats
                    .push(MultipleFilesStat::default());
            }
            self.summary
                .MultipleFilesStats
                .last_mut()
                .unwrap()
                .Filenames
                .push(files);
            self.pending_min.push(min);
            self.pending_max.push(max);
        }
        if let Some(path) = conflict_path {
            self.summary.ConflictInfo.Count += conflicts.len() as u64;
            self.summary.ConflictInfo.Files.push(path);
        }
        drop(kept);
        self.random_state = random_state;
        self.locations.clear();
        self.common_prefix = None;
        self.kv_buffer.reset();
        self.buffered_size = 0;
        self.current_sequence += 1;
        // 关闭路径封存最后一组 MultipleFilesStat。
        if closing {
            if let Some(last) = self.summary.MultipleFilesStats.last_mut() {
                last.build(&self.pending_min, &self.pending_max)?;
            }
            self.pending_min.clear();
            self.pending_max.clear();
        }
        Ok(())
    }
    /// 关闭底层 Writer 并返回汇总。
    /// 对本 Writer：最终 flush、触发关闭回调并返回汇总。
    pub fn close(&mut self) -> Result<WriterSummary> {
        if self.closed {
            return Err(Error::Closed);
        }
        // Go sets this before the final flush, so a failed Close still consumes
        // the writer and every later Close reports the closed error.
        self.closed = true;
        let result = self.flush(true);
        self.common_prefix = None;
        self.locations = Vec::new();
        self.kv_buffer.oversized = Vec::new();
        self.kv_buffer.blocks.Destroy();
        self.buffered_size = 0;
        result?;
        self.summary.WriterID = self.writer_id.clone();
        self.summary.GroupOffset = self.group_offset;
        self.summary.Seq = self.current_sequence;
        (self.on_close)(&self.summary);
        Ok(self.summary.clone())
    }
    /// 已成功写入的数据总字节数。
    pub fn written_bytes(&self) -> i64 {
        self.summary.TotalSize as i64
    }
    /// Go 风格别名。
    pub fn WriteRow(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.write_row(key, value)
    }
    /// Go 风格别名。
    pub fn WrittenBytes(&self) -> i64 {
        self.written_bytes()
    }
    /// Go 风格别名。
    pub fn Close(&mut self) -> Result<WriterSummary> {
        self.close()
    }
}

#[cfg(test)]
#[path = "writer_test.rs"]
mod writer_test;

/// 对单个对象写入执行与 Go `flushKVs` 相同的三次尝试；最终错误原样返回。
fn write_object_with_retry(storage: &WriterStorage, path: &str, data: &[u8]) -> Result<()> {
    let mut last_error = None;
    for _ in 0..FLUSH_KVS_RETRY_TIMES {
        match storage.write(path, data) {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.expect("retry loop executes at least once"))
}

/// 将 Lightning EngineWriter 适配到排序 Writer。
pub struct EngineWriter {
    writer: Writer,
}
impl EngineWriter {
    /// 包装已有 Writer。
    pub fn new(writer: Writer) -> Self {
        Self { writer }
    }
    /// 逐行写入；空切片不触发 IO。
    pub fn append_rows(&mut self, rows: &[(Vec<u8>, Vec<u8>)]) -> Result<()> {
        for (k, v) in rows {
            self.writer.write_row(k, v)?;
        }
        Ok(())
    }
    /// checkpoint 场景使用；实现恒为 true。
    pub fn is_synced(&self) -> bool {
        true
    }
    /// 关闭底层 Writer 并返回汇总。
    pub fn close(&mut self) -> Result<WriterSummary> {
        self.writer.close()
    }
}
/// Go 风格构造入口。
pub fn NewEngineWriter(writer: Writer) -> EngineWriter {
    EngineWriter::new(writer)
}

/// 拼接对象路径，去掉多余斜线。
pub(crate) fn join_path(left: &str, right: &str) -> String {
    format!(
        "{}/{}",
        left.trim_end_matches('/'),
        right.trim_start_matches('/')
    )
}
/// 生成 `p` + 8 位二进制随机分区前缀并拼到路径前。
pub fn rand_partitioned_prefix(prefix: &str, state: &mut u64) -> String {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    join_path(&format!("p{:08b}", (*state & 255) as u8), prefix)
}
/// 验证前缀必须恰为 `p[01]{8}`。
pub fn IsValidPartition(input: &[u8]) -> bool {
    input.len() == 9 && input[0] == b'p' && input[1..].iter().all(|b| *b == b'0' || *b == b'1')
}
/// 格式化吞吐；零时长返回横线，避免除零。
pub fn get_speed(n: u64, duration: f64, is_bytes: bool) -> String {
    if duration == 0.0 {
        "-".into()
    } else if is_bytes {
        format!("{:.2} B/s", n as f64 / duration)
    } else {
        format!("{:.4}", n as f64 / duration)
    }
}
/// 对文件名前缀计算 FNV-1a 64 位种子，使随机分区可复现。
pub fn get_hash(value: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in value.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}
