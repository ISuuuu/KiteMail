//! 只读内存图片的资源入口：拦截一切外部资源。
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request};

use crate::image::{is_allowed_scheme, BlockedResource, MAX_BLOCKED};
use crate::BlockedReason;

/// 只认调用方提供的内存图片，不发起任何网络或文件访问。
pub(crate) struct InlineImageProvider {
    images: HashMap<String, Arc<Vec<u8>>>,
    blocked: Arc<Mutex<Vec<BlockedResource>>>,
}

impl InlineImageProvider {
    pub(crate) fn new(images: HashMap<String, Arc<Vec<u8>>>) -> Self {
        Self {
            images,
            blocked: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 提供给调用方在渲染结束后取回被拦截的资源。
    pub(crate) fn blocked_handle(&self) -> Arc<Mutex<Vec<BlockedResource>>> {
        Arc::clone(&self.blocked)
    }

    fn block(&self, url: &str, reason: BlockedReason) {
        let mut blocked = self.blocked.lock().unwrap();
        if blocked.len() < MAX_BLOCKED {
            blocked.push(BlockedResource {
                url: url.to_owned(),
                reason,
            });
        }
    }
}

impl NetProvider for InlineImageProvider {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        let url = request.url.to_string();
        if !is_allowed_scheme(&request.url) {
            self.block(&url, BlockedReason::SchemeNotAllowed);
            handler.error(url, "scheme not allowed".to_owned());
            return;
        }

        match self.images.get(&url) {
            Some(bytes) => handler.bytes(url, Bytes::from(bytes.as_slice().to_vec())),
            None => {
                self.block(&url, BlockedReason::NotProvided);
                handler.error(url, "resource not provided".to_owned());
            }
        }
    }
}
