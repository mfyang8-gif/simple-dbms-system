pub type PageId = u32;

pub type SlotId = u16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RowId {
    pub page_id: PageId,
    pub slot_id: SlotId,
}

impl RowId {
    /// 按页号和槽号构造行标识
    pub fn new(page_id: PageId, slot_id: SlotId) -> Self {
        Self { page_id, slot_id }
    }
}

impl std::fmt::Display for RowId {
    /// 格式化成 页号:槽号
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RowId(page={}, slot={})", self.page_id, self.slot_id)
    }
}
