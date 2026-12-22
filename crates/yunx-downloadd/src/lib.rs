pub mod aria2;
pub mod bencode;
pub mod classify;
pub mod db;
pub mod ftp;
pub mod magnet;
pub mod manager;
pub mod metalink3;

pub use classify::{decode_private_link, is_normal_download_link};
pub use db::{ENGINE_ARIA2, ENGINE_FTP, STATUS_ACTIVE, STATUS_DONE, STATUS_ERROR, STATUS_PAUSED, STATUS_PENDING, Task};
pub use magnet::{MagnetInfo, TorrentFile};
pub use manager::{Aria2StatusInfo, Hooks, IfExists, Manager, SubmitOpts, SubmitResult};
