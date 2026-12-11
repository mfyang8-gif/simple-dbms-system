use crate::config::MAX_RECORD_SIZE;

pub const MAX_DATA_SIZE: usize = MAX_RECORD_SIZE - 2;

#[derive(Debug, Clone)]
pub struct Record {
    data: Vec<u8>,
}

impl Record {
    /// 用字节构造记录
    pub fn new(data: Vec<u8>) -> std::io::Result<Self> {
        if data.len() > MAX_DATA_SIZE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Record too large: {} bytes, max is {}", data.len(), MAX_DATA_SIZE),
            ));
        }
        Ok(Self { data })
    }

    /// 取出记录字节
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// 返回字节长度
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// 判断是否空记录
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

impl std::fmt::Display for Record {
    /// 显示成字节数
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Record({} bytes)", self.data.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试构造一条记录
    #[test]
    fn test_new_record() {
        let data = b"Hello, DBMS!".to_vec();
        let record = Record::new(data.clone()).unwrap();
        assert_eq!(record.len(), 12);
        assert_eq!(record.data(), &data[..]);
    }

    /// 测试空记录
    #[test]
    fn test_empty_record() {
        let record = Record::new(vec![]).unwrap();
        assert!(record.is_empty());
        assert_eq!(record.len(), 0);
    }

    /// 测试最长记录
    #[test]
    fn test_max_size_record() {
        let data = vec![0xAB; MAX_DATA_SIZE];
        let record = Record::new(data.clone()).unwrap();
        assert_eq!(record.len(), MAX_DATA_SIZE);
    }

    /// 测试超长记录被拒
    #[test]
    fn test_oversized_record_rejected() {
        let data = vec![0xFF; MAX_DATA_SIZE + 1];
        assert!(Record::new(data).is_err());
    }

    /// 测试显示格式
    #[test]
    fn test_display() {
        let record = Record::new(b"test".to_vec()).unwrap();
        assert_eq!(format!("{}", record), "Record(4 bytes)");
    }
}
