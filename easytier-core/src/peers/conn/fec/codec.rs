use reed_solomon_erasure::galois_8::{div, mul, mul_slice_xor};

use crate::{
    foundation::time::{Duration, Instant},
    packet::PEER_MANAGER_HEADER_SIZE,
};

use super::wire;

pub(super) const WINDOW: usize = 20;
pub(super) const RECEIVE_WINDOW: usize = 128;
pub(super) const EQUATION_LIMIT: usize = 64;
pub(super) const RECOVERY_LIFETIME: Duration = Duration::from_millis(200);

/// 为修复帧中的每个源位置独立推导非零 GF(256) 系数；运算顺序与常量属于线缆格式。
pub(super) fn coefficient(repair: u32, index: usize) -> u8 {
    let mut value = ((repair as u64) << 32) | index as u64;
    value = value.wrapping_add(0x9e3779b97f4a7c15);
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
    value ^= value >> 31;
    (value % 255 + 1) as u8
}

/// 每个源符号包含小端 u16 原始长度及完整节点包，较短符号在运算中隐式补零。
pub(super) fn encode_repair<'a, I>(repair: u32, sources: I) -> Vec<u8>
where
    I: IntoIterator<Item = &'a [u8]>,
    I::IntoIter: Clone,
{
    let sources = sources.into_iter();
    let len = sources.clone().map(<[u8]>::len).max().unwrap_or(0);
    let mut output = vec![0; len];
    for (index, source) in sources.enumerate() {
        mul_slice_xor(
            coefficient(repair, index),
            source,
            &mut output[..source.len()],
        );
    }
    output
}

struct Symbol {
    data: Vec<u8>,
    original: bool,
    pending: bool,
}

#[derive(Default)]
struct Slot {
    id: Option<u64>,
    first: Option<Instant>,
    expired: bool,
    symbol: Option<Symbol>,
}

struct Row {
    coefficients: [u8; RECEIVE_WINDOW],
    data: Vec<u8>,
    first: Instant,
}

impl Row {
    fn pivot(&self) -> Option<usize> {
        self.coefficients.iter().position(|&value| value != 0)
    }

    fn add_data(&mut self, factor: u8, data: &[u8]) {
        if self.data.len() < data.len() {
            self.data.reserve_exact(data.len() - self.data.len());
            self.data.resize(data.len(), 0);
        }
        mul_slice_xor(factor, data, &mut self.data[..data.len()]);
    }

    fn add_row(&mut self, factor: u8, row: &Row) {
        self.add_data(factor, &row.data);
        mul_slice_xor(factor, &row.coefficients, &mut self.coefficients);
        // 线性组合不得延长其中最旧证据的存活期。
        self.first = self.first.min(row.first);
    }

    fn normalize(&mut self, pivot: usize) {
        let factor = div(1, self.coefficients[pivot]);
        for value in &mut self.coefficients {
            *value = mul(*value, factor);
        }
        for value in &mut self.data {
            *value = mul(*value, factor);
        }
    }
}

/// 固定元数据与惰性载荷的增量简化行阶梯（RREF）高斯消元解码器。
/// 列号对应接收窗口槽位；只要仍有方程引用旧未知源，该槽位就不会被复用。
pub(super) struct Decoder {
    max_symbol_len: usize,
    slots: Box<[Slot]>,
    rows: Vec<Row>,
    highest: Option<u64>,
    pending_recovered: bool,
}

impl Decoder {
    pub fn new(max_symbol_len: usize) -> Self {
        Self {
            max_symbol_len: max_symbol_len.min(u16::MAX as usize + 2),
            slots: (0..RECEIVE_WINDOW).map(|_| Slot::default()).collect(),
            rows: Vec::with_capacity(EQUATION_LIMIT),
            highest: None,
            pending_recovered: false,
        }
    }

    #[cfg(test)]
    pub fn active_symbols(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| slot.symbol.is_some())
            .count()
    }

    #[cfg(test)]
    pub fn equations(&self) -> usize {
        self.rows.len()
    }

    /// 仅统计载荷分配字节数，不含固定槽位与行元数据开销。
    #[cfg(test)]
    pub fn cached_bytes(&self) -> usize {
        self.slots
            .iter()
            .filter_map(|slot| slot.symbol.as_ref())
            .map(|symbol| symbol.data.capacity())
            .chain(self.rows.iter().map(|row| row.data.capacity()))
            .sum()
    }
    fn discard_slot(&mut self, slot: usize) {
        // 仅清零该列会把包含被淘汰未知符号的方程改写成错误方程，必须连带丢弃相关行。
        self.rows.retain(|row| row.coefficients[slot] == 0);
        self.slots[slot] = Slot::default();
    }

    fn advance(&mut self, id: u64) -> bool {
        let previous = self.highest;
        if let Some(highest) = self.highest {
            if id < highest.saturating_sub((RECEIVE_WINDOW - 1) as u64) {
                return false;
            }
            if id <= highest {
                return true;
            }
        }
        self.highest = Some(id);
        let Some(previous) = previous else {
            return true;
        };
        let minimum = id.saturating_sub((RECEIVE_WINDOW - 1) as u64);
        // 跨度超过一整圈时遍历全部环形槽位，较短推进仅检查高水位线扫过的槽位。
        for offset in 0..(id - previous).min(RECEIVE_WINDOW as u64) {
            let slot = (previous + 1 + offset) as usize % RECEIVE_WINDOW;
            if self.slots[slot].id.is_some_and(|old| old < minimum) {
                self.discard_slot(slot);
            }
        }
        true
    }

    fn slot(&mut self, id: u64, now: Instant) -> Option<usize> {
        if !self.advance(id) {
            return None;
        }
        let index = id as usize % RECEIVE_WINDOW;
        if self.slots[index].id != Some(id) {
            self.discard_slot(index);
            self.slots[index].id = Some(id);
            self.slots[index].first = Some(now);
        }
        (!self.slots[index].expired).then_some(index)
    }

    fn invalid_equations(&mut self) {
        self.rows.clear();
        // 遇到坏方程后原始源包仍可信，但由方程推算出的恢复包可能已被污染，需全部清除。
        for slot in &mut self.slots {
            if slot.symbol.as_ref().is_some_and(|symbol| !symbol.original) {
                slot.symbol = None;
            }
        }
        self.pending_recovered = false;
    }

    pub fn source(&mut self, id: u64, peer: &[u8], now: Instant) {
        self.expire(now);
        if peer.len() > u16::MAX as usize
            || peer.len() + 2 > self.max_symbol_len
            || !wire::eligible_peer(peer)
        {
            return;
        }
        let Some(slot) = self.slot(id, now) else {
            return;
        };
        if let Some(symbol) = &mut self.slots[slot].symbol {
            if symbol.data[2..] == *peer {
                symbol.original = true;
                symbol.pending = false;
                return;
            }
            let original = symbol.original;
            self.invalid_equations();
            if original {
                // 同一序号出现冲突的原始包时标记为失效墓碑，防止后续方程悄悄复活。
                self.slots[slot].symbol = None;
                self.slots[slot].expired = true;
                return;
            }
        }
        let mut data = Vec::with_capacity(peer.len() + 2);
        data.extend_from_slice(&(peer.len() as u16).to_le_bytes());
        data.extend_from_slice(peer);
        self.slots[slot].symbol = Some(Symbol {
            data,
            original: true,
            pending: false,
        });
        if self.substitute(slot).and_then(|()| self.recover()).is_err() {
            self.invalid_equations();
        }
    }

    pub fn repair(&mut self, first: u64, count: usize, repair: u32, data: &[u8], now: Instant) {
        self.expire(now);
        if count == 0
            || count > WINDOW
            || data.len() < PEER_MANAGER_HEADER_SIZE + 2
            || data.len() > self.max_symbol_len
        {
            return;
        }
        let Some(last) = first.checked_add((count - 1) as u64) else {
            return;
        };
        // 修复帧在恢复载荷通过 AEAD 校验前就会进入解码器，拒绝试图大幅跳窗并驱逐活跃源符号的未认证帧。
        if let Some(highest) = self.highest
            && last > highest.saturating_add((RECEIVE_WINDOW * 2) as u64)
        {
            return;
        }
        if !self.advance(last)
            || first
                < self
                    .highest
                    .unwrap()
                    .saturating_sub((RECEIVE_WINDOW - 1) as u64)
        {
            return;
        }
        // 包含已过期槽位的窗口不能复活旧恢复任务，去重窗口的存活期长于解码器槽位。
        for id in first..=last {
            if self.slot(id, now).is_none() {
                return;
            }
        }
        let mut row = Row {
            coefficients: [0; RECEIVE_WINDOW],
            data: data.to_vec(),
            first: now,
        };
        for (index, id) in (first..=last).enumerate() {
            let slot = id as usize % RECEIVE_WINDOW;
            let factor = coefficient(repair, index);
            row.first = row.first.min(self.slots[slot].first.unwrap());
            if let Some(symbol) = &self.slots[slot].symbol {
                row.add_data(factor, &symbol.data);
            } else {
                row.coefficients[slot] = factor;
            }
        }
        if self.insert(row).and_then(|()| self.recover()).is_err() {
            self.invalid_equations();
        }
    }

    fn insert(&mut self, mut row: Row) -> Result<(), ()> {
        for existing in &self.rows {
            let pivot = existing.pivot().unwrap();
            let factor = row.coefficients[pivot];
            if factor != 0 {
                row.add_row(factor, existing);
            }
        }
        let Some(pivot) = row.pivot() else {
            return if row.data.iter().any(|&value| value != 0) {
                Err(())
            } else {
                Ok(())
            };
        };
        row.normalize(pivot);
        for existing in &mut self.rows {
            let factor = existing.coefficients[pivot];
            if factor != 0 {
                existing.add_row(factor, &row);
            }
        }
        if self.rows.len() == EQUATION_LIMIT {
            let oldest = self
                .rows
                .iter()
                .enumerate()
                .min_by_key(|(_, row)| row.first)
                .unwrap()
                .0;
            self.rows.remove(oldest);
        }
        let index = self
            .rows
            .binary_search_by_key(&pivot, |row| row.pivot().unwrap())
            .unwrap_err();
        self.rows.insert(index, row);
        Ok(())
    }

    fn substitute(&mut self, slot: usize) -> Result<(), ()> {
        if self.rows.iter().all(|row| row.coefficients[slot] == 0) {
            return Ok(());
        }
        // 新到达的源符号可能取代现有主元；取出所有方程代入后再重新插入，以重新消去后续主元冲突。
        // 全程仅使用固定栈数组存放行元数据，不克隆任何符号载荷。
        let mut rows: [Option<Row>; EQUATION_LIMIT] = std::array::from_fn(|_| self.rows.pop());
        for mut row in rows.iter_mut().rev().filter_map(Option::take) {
            let factor = row.coefficients[slot];
            if factor != 0 {
                row.add_data(factor, &self.slots[slot].symbol.as_ref().unwrap().data);
                row.first = row.first.min(self.slots[slot].first.unwrap());
                row.coefficients[slot] = 0;
            }
            self.insert(row)?;
        }
        Ok(())
    }

    fn recover(&mut self) -> Result<(), ()> {
        // 所有方程均已对各主元完成约简，单未知数所在列在其他行中已为零，无需递归回代。
        let mut index = 0;
        while index < self.rows.len() {
            let pivot = self.rows[index].pivot().unwrap();
            if self.rows[index]
                .coefficients
                .iter()
                .filter(|&&value| value != 0)
                .count()
                != 1
            {
                index += 1;
                continue;
            }
            let mut row = self.rows.remove(index);
            let len = peer_length(&row.data).ok_or(())?;
            row.data.truncate(len + 2);
            self.slots[pivot].first = Some(row.first.min(self.slots[pivot].first.unwrap()));
            self.slots[pivot].symbol = Some(Symbol {
                data: row.data,
                original: false,
                pending: true,
            });
            self.pending_recovered = true;
        }
        Ok(())
    }

    /// 返回借用自缓存的节点包切片，仅在向下游交付该包时复制，避免复制整个编码窗口。
    pub fn take_recovered(&mut self) -> Option<(u64, &[u8], Instant)> {
        if !self.pending_recovered {
            return None;
        }
        for slot in &mut self.slots {
            let Some(symbol) = &mut slot.symbol else {
                continue;
            };
            if symbol.pending {
                symbol.pending = false;
                return Some((slot.id.unwrap(), &symbol.data[2..], slot.first.unwrap()));
            }
        }
        // 删除、过期或去重路径可能遗留保守的待恢复标记，此处归零。
        self.pending_recovered = false;
        None
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.slots
            .iter()
            .filter(|slot| !slot.expired)
            .filter_map(|slot| slot.first.map(|first| first + RECOVERY_LIFETIME))
            .chain(self.rows.iter().map(|row| row.first + RECOVERY_LIFETIME))
            .min()
    }

    pub fn expire(&mut self, now: Instant) {
        self.rows.retain(|row| row.first + RECOVERY_LIFETIME > now);
        for index in 0..RECEIVE_WINDOW {
            if !self.slots[index].expired
                && self.slots[index]
                    .first
                    .is_some_and(|first| first + RECOVERY_LIFETIME <= now)
            {
                self.rows.retain(|row| row.coefficients[index] == 0);
                self.slots[index].symbol = None;
                self.slots[index].expired = true;
            }
        }
    }
}

fn peer_length(symbol: &[u8]) -> Option<usize> {
    if symbol.len() < PEER_MANAGER_HEADER_SIZE + 2 {
        return None;
    }
    let len = u16::from_le_bytes(symbol[..2].try_into().unwrap()) as usize;
    if len < PEER_MANAGER_HEADER_SIZE
        || len + 2 > symbol.len()
        || !wire::eligible_peer(&symbol[2..2 + len])
        || symbol[2 + len..].iter().any(|&value| value != 0)
    {
        return None;
    }
    Some(len)
}

#[cfg(test)]
#[path = "codec_tests.rs"]
mod tests;
