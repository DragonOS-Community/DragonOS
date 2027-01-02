//! /proc/net - 网络相关的 procfs 视图
//!
//! 目标：对齐 Linux /proc/net 的访问语义（目录 + 多个只读文件），并提供可扩展的结构，
//! 便于后续添加如 /proc/net/dev, /proc/net/route, /proc/net/tcp 等条目。

use crate::filesystem::{
    procfs::{
        template::{
            lookup_child_from_table, populate_children_from_table, DirOps, ProcDir, ProcDirBuilder,
        },
        Builder,
    },
    vfs::{IndexNode, InodeMode},
};
use alloc::sync::{Arc, Weak};
use system_error::SystemError;

mod arp;
mod dev;
mod ipv6_route;
mod protocols;
mod route;
mod tcp;
use super::pid::ProcPidTarget;
use crate::process::{namespace::net_namespace::NetNamespace, ProcessManager};
use core::fmt::{self, Write};

use arp::ArpFileOps;
use dev::DevFileOps;
use ipv6_route::Ipv6RouteFileOps;
use protocols::ProtocolsFileOps;
use route::RouteFileOps;

/// /proc/net 目录 DirOps
#[derive(Clone, Debug)]
pub struct NetDirOps(Option<ProcPidTarget>);

impl NetDirOps {
    pub fn new_inode(parent: Weak<dyn IndexNode>) -> Arc<dyn IndexNode> {
        Self(None).build(parent)
    }

    pub(super) fn for_task(
        target: ProcPidTarget,
        parent: Weak<dyn IndexNode>,
    ) -> Arc<dyn IndexNode> {
        Self(Some(target)).build(parent)
    }

    fn namespace(&self) -> Result<Arc<NetNamespace>, SystemError> {
        match &self.0 {
            None => Ok(ProcessManager::current_netns()),
            Some(target) => target
                .task()
                .and_then(|task| task.try_nsproxy())
                .map(|proxy| proxy.net_ns.clone())
                .ok_or(SystemError::ENOENT),
        }
    }

    fn build(self, parent: Weak<dyn IndexNode>) -> Arc<dyn IndexNode> {
        ProcDirBuilder::new(self, InodeMode::from_bits_truncate(0o555))
            .parent(parent)
            .build()
            .unwrap()
    }

    /// 静态条目表：/proc/net 下的文件/目录
    ///
    /// 设计上在这里集中注册，后续新增条目只需要在该模块添加对应 file/dir ops 并加入表。
    #[expect(clippy::type_complexity)]
    const STATIC_ENTRIES: &'static [(
        &'static str,
        fn(&Self, Weak<dyn IndexNode>) -> Arc<dyn IndexNode>,
    )] = &[
        ("arp", ArpFileOps::new_inode),
        ("dev", DevFileOps::new_inode),
        ("protocols", |_, parent| ProtocolsFileOps::new_inode(parent)),
        ("tcp", |view, parent| {
            tcp::TcpFileOps::new_inode(view, parent, smoltcp::wire::IpVersion::Ipv4)
        }),
        ("tcp6", |view, parent| {
            tcp::TcpFileOps::new_inode(view, parent, smoltcp::wire::IpVersion::Ipv6)
        }),
        ("ipv6_route", Ipv6RouteFileOps::new_inode),
        ("route", RouteFileOps::new_inode),
    ];
}

impl DirOps for NetDirOps {
    fn lookup_child(
        &self,
        dir: &ProcDir<Self>,
        name: &str,
    ) -> Result<Arc<dyn IndexNode>, SystemError> {
        let mut cached_children = dir.cached_children().write();

        if let Some(child) =
            lookup_child_from_table(name, &mut cached_children, Self::STATIC_ENTRIES, |f| {
                (f)(self, dir.self_ref_weak().clone())
            })
        {
            return Ok(child);
        }

        Err(SystemError::ENOENT)
    }

    fn populate_children(&self, dir: &ProcDir<Self>) {
        let mut cached_children = dir.cached_children().write();
        populate_children_from_table(&mut cached_children, Self::STATIC_ENTRIES, |f| {
            (f)(self, dir.self_ref_weak().clone())
        });
    }
}

struct LineWriter<'a>(&'a mut [u8]);

impl Write for LineWriter<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let (field, remaining) = core::mem::take(&mut self.0)
            .split_at_mut_checked(text.len())
            .ok_or(fmt::Error)?;
        field.copy_from_slice(text.as_bytes());
        self.0 = remaining;
        Ok(())
    }
}
