//! 共享剪贴板单轮传输：在已建立的长连接上完成一次文本或文件批次。

mod files;
#[cfg(test)]
mod tests;
mod transfer;
mod wire;

pub use transfer::Transfer;
