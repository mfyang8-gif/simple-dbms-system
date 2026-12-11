use crate::record::Record;

pub const MAX_VARCHAR_LEN: usize = 255;

/// 算位图占几个字节
#[inline]
pub fn null_bitmap_len(col_count: usize) -> usize {
    col_count.div_ceil(8)
}

#[derive(Debug, Clone)]
pub struct Row {
    data: Vec<u8>,
}

impl Row {
    /// 用原始字节建行
    pub fn from_bytes(data: Vec<u8>) -> Self {
        Self { data }
    }

    /// 取行的原始字节
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// 转成可入库的记录
    pub fn to_record(&self) -> std::io::Result<Record> {
        Record::new(self.data.clone())
    }

    /// 从记录还原成行
    pub fn from_record(record: &Record) -> Self {
        Self {
            data: record.data().to_vec(),
        }
    }

    /// 返回位图字节数
    pub fn bitmap_len(&self) -> usize {
        self.data.first().copied().unwrap_or(0) as usize
    }

    /// 第 col 列是否为空
    pub fn is_null(&self, col: usize) -> bool {
        let bitmap_len = self.bitmap_len();
        if bitmap_len == 0 {
            return false;
        }
        let byte_index = 1 + col / 8;
        if byte_index >= 1 + bitmap_len {
            return false;
        }
        (self.data[byte_index] >> (col % 8)) & 1 == 1
    }

    /// 建读取游标
    pub fn cursor(&self) -> RowCursor<'_> {
        let bitmap_len = self.bitmap_len();
        RowCursor {
            data: &self.data,
            pos: 1 + bitmap_len,
            col: 0,
            bitmap_len,
        }
    }

    /// 建游标并校验列数
    pub fn cursor_with_cols(&self, col_count: usize) -> std::io::Result<RowCursor<'_>> {
        let expected = null_bitmap_len(col_count);
        let actual = self.bitmap_len();
        if actual != expected {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "row format mismatch: null bitmap is {} bytes, schema expects {} \
                     (数据文件格式已升级，请删除 ./data/db.db 与 ./data/db.log 重建)",
                    actual, expected
                ),
            ));
        }
        Ok(self.cursor())
    }
}

pub struct RowBuilder {
    values: Vec<u8>,
    nulls: Vec<bool>,
}

impl RowBuilder {
    /// 建空构建器
    pub fn new() -> Self {
        Self { values: Vec::new(), nulls: Vec::new() }
    }

    /// 已写入的列数
    pub fn col_count(&self) -> usize {
        self.nulls.len()
    }

    /// 写一个 INT 列
    pub fn put_int(mut self, value: u32) -> Self {
        self.values.extend_from_slice(&value.to_le_bytes());
        self.nulls.push(false);
        self
    }

    /// 写一个字符串列
    pub fn put_varchar(mut self, value: &str) -> std::io::Result<Self> {
        let bytes = value.as_bytes();
        if bytes.len() > MAX_VARCHAR_LEN {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "VARCHAR too long: {} bytes, max is {}",
                    bytes.len(),
                    MAX_VARCHAR_LEN
                ),
            ));
        }
        self.values.push(bytes.len() as u8);
        self.values.extend_from_slice(bytes);
        self.nulls.push(false);
        Ok(self)
    }

    /// 写一个空列
    pub fn put_null(mut self) -> Self {
        self.nulls.push(true);
        self
    }

    /// 拼成一行字节
    pub fn build(self) -> Row {
        let bitmap_len = null_bitmap_len(self.nulls.len());
        let mut data = Vec::with_capacity(1 + bitmap_len + self.values.len());

        data.push(bitmap_len as u8);
        data.resize(1 + bitmap_len, 0);

        for (i, is_null) in self.nulls.iter().enumerate() {
            if *is_null {
                data[1 + i / 8] |= 1 << (i % 8);
            }
        }

        data.extend_from_slice(&self.values);
        Row { data }
    }
}

#[derive(Debug)]
pub struct RowCursor<'a> {
    data: &'a [u8],
    pos: usize,
    col: usize,
    bitmap_len: usize,
}

impl<'a> RowCursor<'a> {
    /// 当前列是否为空
    pub fn is_null(&self) -> bool {
        if self.bitmap_len == 0 {
            return false;
        }
        let byte_index = 1 + self.col / 8;
        if byte_index >= 1 + self.bitmap_len {
            return false;
        }
        (self.data[byte_index] >> (self.col % 8)) & 1 == 1
    }

    /// 当前列号
    pub fn col_index(&self) -> usize {
        self.col
    }

    /// 读 INT，为空则报错
    pub fn get_int(&mut self) -> std::io::Result<u32> {
        self.get_int_opt()?.ok_or_else(|| std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("column {} is NULL, cannot read as INT", self.col),
        ))
    }

    /// 读 INT，为空返回 None
    pub fn get_int_opt(&mut self) -> std::io::Result<Option<u32>> {
        let col = self.col;
        self.col += 1;
        if self.is_null_before() {
            return Ok(None);
        }
        if self.pos + 4 > self.data.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!(
                    "Not enough bytes for INT at column {}: need 4, have {}",
                    col,
                    self.data.len() - self.pos
                ),
            ));
        }
        let value = u32::from_le_bytes(self.data[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        Ok(Some(value))
    }

    /// 读字符串，为空则报错
    pub fn get_varchar(&mut self) -> std::io::Result<&'a str> {
        self.get_varchar_opt()?.ok_or_else(|| std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("column {} is NULL, cannot read as VARCHAR", self.col),
        ))
    }

    /// 读字符串，为空返回 None
    pub fn get_varchar_opt(&mut self) -> std::io::Result<Option<&'a str>> {
        let col = self.col;
        self.col += 1;
        if self.is_null_before() {
            return Ok(None);
        }
        if self.pos >= self.data.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("Not enough bytes for VARCHAR length at column {}", col),
            ));
        }
        let len = self.data[self.pos] as usize;
        self.pos += 1;

        if self.pos + len > self.data.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!(
                    "Not enough bytes for VARCHAR data at column {}: need {}, have {}",
                    col,
                    len,
                    self.data.len() - self.pos
                ),
            ));
        }
        let s = std::str::from_utf8(&self.data[self.pos..self.pos + len]).map_err(|e| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, format!("Invalid UTF-8: {}", e))
        })?;
        self.pos += len;
        Ok(Some(s))
    }

    /// 判断刚取走的那列是否为空
    fn is_null_before(&self) -> bool {
        let target = self.col - 1;
        if self.bitmap_len == 0 {
            return false;
        }
        let byte_index = 1 + target / 8;
        if byte_index >= 1 + self.bitmap_len {
            return false;
        }
        (self.data[byte_index] >> (target % 8)) & 1 == 1
    }

    /// 是否读完
    pub fn is_eof(&self) -> bool {
        self.pos >= self.data.len()
    }

    /// 当前读取位置
    pub fn position(&self) -> usize {
        self.pos
    }
}

impl std::fmt::Display for Row {
    /// 显示成字节数
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Row({} bytes)", self.data.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试 INT 往返
    #[test]
    fn test_int_roundtrip() {
        let row = RowBuilder::new().put_int(42).build();
        let mut cursor = row.cursor();
        assert_eq!(cursor.get_int().unwrap(), 42);
        assert!(cursor.is_eof());
    }

    /// 测试字符串往返
    #[test]
    fn test_varchar_roundtrip() {
        let row = RowBuilder::new().put_varchar("Hello").unwrap().build();
        let mut cursor = row.cursor();
        assert_eq!(cursor.get_varchar().unwrap(), "Hello");
        assert!(cursor.is_eof());
    }

    /// 测试空串往返
    #[test]
    fn test_empty_varchar() {
        let row = RowBuilder::new().put_varchar("").unwrap().build();
        let mut cursor = row.cursor();
        assert_eq!(cursor.get_varchar().unwrap(), "");
        assert!(cursor.is_eof());
    }

    /// 测试多列往返
    #[test]
    fn test_multi_column_roundtrip() {
        let row = RowBuilder::new()
            .put_int(1)
            .put_varchar("Alice").unwrap()
            .put_int(25)
            .put_varchar("Engineering").unwrap()
            .build();

        let mut cursor = row.cursor();
        assert_eq!(cursor.get_int().unwrap(), 1);
        assert_eq!(cursor.get_varchar().unwrap(), "Alice");
        assert_eq!(cursor.get_int().unwrap(), 25);
        assert_eq!(cursor.get_varchar().unwrap(), "Engineering");
        assert!(cursor.is_eof());
    }

    /// 测试经记录再读回
    #[test]
    fn test_record_roundtrip() {
        let row = RowBuilder::new()
            .put_int(100)
            .put_varchar("test").unwrap()
            .build();

        let record = row.to_record().unwrap();
        let restored = Row::from_record(&record);

        let mut cursor = restored.cursor();
        assert_eq!(cursor.get_int().unwrap(), 100);
        assert_eq!(cursor.get_varchar().unwrap(), "test");
    }

    /// 测试超长字符串被拒
    #[test]
    fn test_varchar_too_long() {
        let long_str = "a".repeat(MAX_VARCHAR_LEN + 1);
        let result = RowBuilder::new().put_varchar(&long_str);
        assert!(result.is_err());
    }

    /// 测试最长字符串
    #[test]
    fn test_max_varchar() {
        let max_str = "x".repeat(MAX_VARCHAR_LEN);
        let row = RowBuilder::new().put_varchar(&max_str).unwrap().build();
        let mut cursor = row.cursor();
        assert_eq!(cursor.get_varchar().unwrap(), max_str.as_str());
    }

    /// 测试字节不足报错
    #[test]
    fn test_cursor_underflow_int() {
        let row = RowBuilder::new().put_varchar("hi").unwrap().build();
        let mut cursor = row.cursor();
        assert!(cursor.get_int().is_err());
    }

    /// 测试中文往返
    #[test]
    fn test_chinese_varchar() {
        let row = RowBuilder::new()
            .put_int(1)
            .put_varchar("张三").unwrap()
            .put_varchar("工程部").unwrap()
            .build();

        let mut cursor = row.cursor();
        assert_eq!(cursor.get_int().unwrap(), 1);
        assert_eq!(cursor.get_varchar().unwrap(), "张三");
        assert_eq!(cursor.get_varchar().unwrap(), "工程部");
        assert!(cursor.is_eof());
    }

    /// 测试连续多个 INT
    #[test]
    fn test_multiple_ints() {
        let row = RowBuilder::new()
            .put_int(0)
            .put_int(u32::MAX)
            .put_int(12345)
            .build();

        let mut cursor = row.cursor();
        assert_eq!(cursor.get_int().unwrap(), 0);
        assert_eq!(cursor.get_int().unwrap(), u32::MAX);
        assert_eq!(cursor.get_int().unwrap(), 12345);
        assert!(cursor.is_eof());
    }

    /// 测试字节级格式
    #[test]
    fn test_serialization_format() {
        let row = RowBuilder::new()
            .put_int(1)
            .put_varchar("AB").unwrap()
            .build();
        let data = row.data();

        assert_eq!(data[0], 1);
        assert_eq!(data[1], 0x00);
        assert_eq!(&data[2..6], &[0x01, 0x00, 0x00, 0x00]);
        assert_eq!(data[6], 2);
        assert_eq!(&data[7..9], b"AB");
        assert_eq!(data.len(), 9);
    }

    /// 测试 NULL 只占一位
    #[test]
    fn test_null_occupies_only_one_bit() {
        let row = RowBuilder::new()
            .put_null()
            .put_int(42)
            .put_null()
            .build();

        assert_eq!(row.data().len(), 6);
        assert!(row.is_null(0));
        assert!(!row.is_null(1));
        assert!(row.is_null(2));
        assert_eq!(row.data()[1], 0b101);
    }

    /// 测试混合 NULL 往返
    #[test]
    fn test_null_roundtrip_mixed() {
        let row = RowBuilder::new()
            .put_int(7)
            .put_null()
            .put_varchar("Bob").unwrap()
            .build();

        let mut cursor = row.cursor_with_cols(3).unwrap();
        assert_eq!(cursor.get_int_opt().unwrap(), Some(7));
        assert_eq!(cursor.get_varchar_opt().unwrap(), None);
        assert_eq!(cursor.get_varchar_opt().unwrap(), Some("Bob"));
        assert!(cursor.is_eof());
    }

    /// 测试对空列读 INT 报错
    #[test]
    fn test_get_int_on_null_column_errors() {
        let row = RowBuilder::new().put_null().put_int(42).build();
        let mut cursor = row.cursor();
        let err = cursor.get_int().unwrap_err();
        assert!(err.to_string().contains("is NULL"), "got: {}", err);
    }

    /// 测试跨字节的 NULL
    #[test]
    fn test_null_across_byte_boundary() {
        let mut builder = RowBuilder::new();
        for i in 0..10 {
            builder = if i == 8 { builder.put_null() } else { builder.put_int(i) };
        }
        let row = builder.build();

        assert_eq!(row.bitmap_len(), 2);
        assert!(row.is_null(8));
        assert!(!row.is_null(7));
        assert!(!row.is_null(9));

        let mut cursor = row.cursor_with_cols(10).unwrap();
        for i in 0..10 {
            let got = cursor.get_int_opt().unwrap();
            assert_eq!(got, if i == 8 { None } else { Some(i) }, "column {}", i);
        }
    }

    /// 测试老格式被拒
    #[test]
    fn test_cursor_with_cols_rejects_old_format() {
        let old = Row::from_bytes(vec![0x03, 0x00, 0x00, 0x00, 0x02, b'A', b'B']);
        let err = old.cursor_with_cols(2).unwrap_err();
        assert!(
            err.to_string().contains("row format mismatch"),
            "expected format mismatch, got: {}",
            err
        );

        let sneaky = Row::from_bytes(vec![0x01, 0x00, 0x00, 0x00, 0x02, b'A', b'B']);
        assert!(sneaky.cursor_with_cols(3).is_ok(), "位图长度恰好对得上时只能放行");
    }

    /// 测试整行全空
    #[test]
    fn test_all_null_row() {
        let row = RowBuilder::new().put_null().put_null().build();
        let mut cursor = row.cursor_with_cols(2).unwrap();
        assert_eq!(cursor.get_int_opt().unwrap(), None);
        assert_eq!(cursor.get_varchar_opt().unwrap(), None);
        assert!(cursor.is_eof(), "NULL 列不该消耗值区字节");
    }
}
