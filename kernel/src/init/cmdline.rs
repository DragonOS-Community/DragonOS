use core::{
    cell::UnsafeCell,
    str,
    sync::atomic::{fence, Ordering},
};

use alloc::{ffi::CString, string::String, vec::Vec};

use crate::libs::spinlock::SpinLock;

use super::boot_params;

#[::linkme::distributed_slice]
pub static KCMDLINE_PARAM_EARLY_KV: [KernelCmdlineParameter] = [..];

#[::linkme::distributed_slice]
pub static KCMDLINE_PARAM_KV: [KernelCmdlineParameter] = [..];

#[::linkme::distributed_slice]
pub static KCMDLINE_PARAM_ARG: [KernelCmdlineParameter] = [..];

static KERNEL_CMDLINE_PARAM_MANAGER: KernelCmdlineManager = KernelCmdlineManager::new();

#[inline(always)]
pub fn kenrel_cmdline_param_manager() -> &'static KernelCmdlineManager {
    &KERNEL_CMDLINE_PARAM_MANAGER
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KCmdlineParamType {
    /// bool类型参数
    Arg,
    /// key-value类型参数
    KV,
    /// 内存管理初始化之前的KV参数
    EarlyKV,
}

pub struct KernelCmdlineParamBuilder {
    name: &'static str,
    ty: KCmdlineParamType,
    default_str: &'static str,
    default_bool: bool,
    inv: bool,
}

#[allow(dead_code)]
impl KernelCmdlineParamBuilder {
    pub const fn new(name: &'static str, ty: KCmdlineParamType) -> Self {
        Self {
            name,
            ty,
            default_str: "",
            default_bool: false,
            inv: false,
        }
    }

    pub const fn default_str(mut self, default_str: &'static str) -> Self {
        self.default_str = default_str;
        self
    }

    pub const fn default_bool(mut self, default_bool: bool) -> Self {
        self.default_bool = default_bool;
        self
    }

    pub const fn inv(mut self, inv: bool) -> Self {
        self.inv = inv;
        self
    }

    pub const fn build_early_kv(self) -> Option<KernelCmdlineEarlyKV> {
        if matches!(self.ty, KCmdlineParamType::EarlyKV) {
            Some(KernelCmdlineEarlyKV {
                name: self.name,
                default: self.default_str,
                state: ParamCell::new(EarlyValue {
                    bytes: [0; KernelCmdlineEarlyKV::VALUE_MAX_LEN],
                    len: 0,
                }),
            })
        } else {
            None
        }
    }

    pub const fn build(self) -> Option<KernelCmdlineParameter> {
        match self.ty {
            KCmdlineParamType::Arg => Some(KernelCmdlineParameter::Arg(KernelCmdlineArg {
                name: self.name,
                inv: self.inv,
                default: self.default_bool,
                state: ParamCell::new(self.default_bool),
            })),
            KCmdlineParamType::KV => Some(KernelCmdlineParameter::KV(KernelCmdlineKV {
                name: self.name,
                default: self.default_str,
                state: ParamCell::new(None),
            })),
            _ => None,
        }
    }
}

#[allow(dead_code)]
pub enum KernelCmdlineParameter {
    Arg(KernelCmdlineArg),
    KV(KernelCmdlineKV),
    EarlyKV(&'static KernelCmdlineEarlyKV),
}

#[allow(dead_code)]
impl KernelCmdlineParameter {
    pub fn name(&self) -> &str {
        match self {
            KernelCmdlineParameter::Arg(v) => v.name,
            KernelCmdlineParameter::KV(v) => v.name,
            KernelCmdlineParameter::EarlyKV(v) => v.name,
        }
    }

    /// 获取bool类型参数的值
    pub fn value_bool(&self) -> Option<bool> {
        match self {
            KernelCmdlineParameter::Arg(v) => Some(v.value()),
            _ => None,
        }
    }

    /// 获取key-value类型参数的值
    pub fn value_str(&self) -> Option<&str> {
        match self {
            KernelCmdlineParameter::Arg(_) => None,
            KernelCmdlineParameter::KV(v) => v
                .state
                .get()
                .value
                .as_ref()
                .and_then(|v| str::from_utf8(v.as_bytes()).ok()),
            KernelCmdlineParameter::EarlyKV(v) => v.value_str(),
        }
    }

    pub fn is_arg(&self) -> bool {
        matches!(self, KernelCmdlineParameter::Arg(_))
    }

    pub fn is_kv(&self) -> bool {
        matches!(self, KernelCmdlineParameter::KV(_))
    }

    pub fn is_early_kv(&self) -> bool {
        matches!(self, KernelCmdlineParameter::EarlyKV(_))
    }

    pub fn was_supplied(&self) -> bool {
        match self {
            KernelCmdlineParameter::Arg(v) => v.was_supplied(),
            KernelCmdlineParameter::KV(v) => v.state.get().supplied,
            KernelCmdlineParameter::EarlyKV(v) => v.state.get().supplied,
        }
    }
}

/// The part of a parameter that the parser writes during boot.
///
/// Parameters are registered as immutable statics. The compiler may assume
/// that they keep their initial value, except inside an `UnsafeCell`.
#[derive(Debug)]
struct ParamCell<T>(UnsafeCell<ParamState<T>>);

#[derive(Debug)]
struct ParamState<T> {
    value: T,
    initialized: bool,
    supplied: bool,
}

// SAFETY: the callers of `get_mut` exclude every other access. All other
// access is read-only.
unsafe impl<T: Sync> Sync for ParamCell<T> {}

impl<T> ParamCell<T> {
    const fn new(value: T) -> Self {
        Self(UnsafeCell::new(ParamState {
            value,
            initialized: false,
            supplied: false,
        }))
    }

    fn get(&self) -> &ParamState<T> {
        // SAFETY: the callers of `get_mut` exclude this access.
        unsafe { &*self.0.get() }
    }

    /// # Safety
    ///
    /// 只能在内核初始化阶段pid0使用！
    /// No other reference to the state may be in use at the same time.
    #[allow(clippy::mut_from_ref)]
    unsafe fn get_mut(&self) -> &mut ParamState<T> {
        &mut *self.0.get()
    }
}

#[derive(Debug)]
pub struct KernelCmdlineArg {
    name: &'static str,
    /// 是否反转
    inv: bool,
    default: bool,
    state: ParamCell<bool>,
}

impl KernelCmdlineArg {
    pub fn value(&self) -> bool {
        self.state.get().value
    }

    pub fn was_supplied(&self) -> bool {
        self.state.get().supplied
    }
}

pub struct KernelCmdlineKV {
    pub name: &'static str,
    pub default: &'static str,
    state: ParamCell<Option<CString>>,
}

/// 在内存管理初始化之前的KV参数
pub struct KernelCmdlineEarlyKV {
    pub name: &'static str,
    pub default: &'static str,
    state: ParamCell<EarlyValue>,
}

/// A value stored before the heap is available.
struct EarlyValue {
    bytes: [u8; KernelCmdlineEarlyKV::VALUE_MAX_LEN],
    len: usize,
}

impl EarlyValue {
    fn set(&mut self, value: &str) {
        self.len = value.len().min(self.bytes.len());
        self.bytes[..self.len].copy_from_slice(&value.as_bytes()[..self.len]);
    }
}

#[allow(dead_code)]
impl KernelCmdlineEarlyKV {
    pub const VALUE_MAX_LEN: usize = 256;

    pub fn value(&self) -> &[u8] {
        let value = &self.state.get().value;
        &value.bytes[..value.len]
    }

    pub fn value_str(&self) -> Option<&str> {
        core::str::from_utf8(self.value()).ok()
    }
}

pub struct KernelCmdlineManager {
    inner: SpinLock<InnerKernelCmdlineManager>,
}

pub(super) struct InnerKernelCmdlineManager {
    /// init进程的路径
    init_path: Option<CString>,
    init_args: Vec<CString>,
    init_envs: Vec<CString>,
}

impl KernelCmdlineManager {
    const fn new() -> Self {
        Self {
            inner: SpinLock::new(InnerKernelCmdlineManager {
                init_path: None,
                init_args: Vec::new(),
                init_envs: Vec::new(),
            }),
        }
    }

    pub(super) fn init_proc_path(&self) -> Option<CString> {
        self.inner.lock().init_path.clone()
    }

    pub(super) fn init_proc_args(&self) -> Vec<CString> {
        self.inner.lock().init_args.clone()
    }

    pub(super) fn init_proc_envs(&self) -> Vec<CString> {
        self.inner.lock().init_envs.clone()
    }

    /// 在内存管理初始化之前设置部分参数
    pub fn early_init(&self) {
        let boot_params = boot_params().read();

        for argument in self.split_args(boot_params.boot_cmdline_str()) {
            let (node, option, value) = match self.split_arg(argument) {
                Some(v) => v,
                None => continue,
            };
            // 查找参数
            if let Some(param) = self.find_param(node, option, KCmdlineParamType::EarlyKV) {
                match param {
                    KernelCmdlineParameter::EarlyKV(p) => {
                        let state = unsafe { p.state.get_mut() };
                        if let Some(value) = value {
                            state.value.set(value);
                        }
                        state.initialized = true;
                        state.supplied = true;
                    }
                    _ => unreachable!(),
                }
                fence(Ordering::SeqCst);
            }
        }

        // 初始化默认值
        KCMDLINE_PARAM_EARLY_KV.iter().for_each(|x| {
            if let KernelCmdlineParameter::EarlyKV(v) = x {
                let state = unsafe { v.state.get_mut() };
                if !state.initialized {
                    state.value.set(v.default);
                    state.initialized = true;
                }
            }
        });
    }

    /// 在内存管理初始化之后设置命令行参数
    pub fn init(&self) {
        let mut inner = self.inner.lock();
        let boot_params = boot_params().read();
        // `--`以后的参数都是init进程的参数
        let mut kernel_cmdline_end = false;
        for argument in self.split_args(boot_params.boot_cmdline_str()) {
            if kernel_cmdline_end {
                Self::push_init_arg(&mut inner, argument);
                continue;
            }

            if argument == "--" {
                kernel_cmdline_end = true;
                continue;
            }

            log::debug!("cmdline: argument: {:?} ", argument);
            let (node, option, value) = match self.split_arg(argument) {
                Some(v) => v,
                None => continue,
            };
            if node.is_none() && option == "init" && value.is_some() {
                if let Some(val) = value {
                    Self::set_init_path(&mut inner, val);
                }
                continue;
            }
            // log::debug!(
            //     "cmdline: node: {:?}, option: {:?}, value: {:?}",
            //     node,
            //     option,
            //     value
            // );
            if let Some(param) = self.find_param(node, option, KCmdlineParamType::KV) {
                match param {
                    KernelCmdlineParameter::KV(p) => {
                        let Some(value) = value else {
                            log::warn!("cmdline: key-value parameter {} has no value", p.name);
                            continue;
                        };
                        let state = unsafe { p.state.get_mut() };
                        if state.value.is_some() {
                            log::warn!("cmdline: parameter {} is set twice", p.name);
                            continue;
                        }

                        state.value = Some(CString::new(value).unwrap());
                        state.initialized = true;
                        state.supplied = true;
                    }
                    _ => unreachable!(),
                }
                fence(Ordering::SeqCst);
            } else if let Some(param) = self.find_param(node, option, KCmdlineParamType::Arg) {
                match param {
                    KernelCmdlineParameter::Arg(p) => {
                        let state = unsafe { p.state.get_mut() };
                        if state.initialized {
                            log::warn!("cmdline: parameter {} is set twice", p.name);
                            continue;
                        }
                        state.value = !p.inv;
                        state.initialized = true;
                        state.supplied = true;
                    }
                    _ => unreachable!(),
                }
                fence(Ordering::SeqCst);
            } else if node.is_none() {
                if let Some(val) = value {
                    Self::set_init_env(&mut inner, option, val);
                } else if !option.is_empty() {
                    Self::push_init_arg(&mut inner, option);
                }
            }
        }
        fence(Ordering::SeqCst);
        // 初始化默认值
        self.default_initialize();
        // 处理loglevel参数
        crate::debug::klog::loglevel::handle_loglevel_param();
        crate::time::clocksource::handle_clocksource_cmdline_param();
        fence(Ordering::SeqCst);
    }

    fn set_init_path(inner: &mut InnerKernelCmdlineManager, path: &str) {
        inner.init_path = Some(CString::new(path).unwrap());
        inner.init_args.clear();
    }

    fn push_init_arg(inner: &mut InnerKernelCmdlineManager, arg: &str) {
        if !arg.is_empty() {
            inner.init_args.push(CString::new(arg).unwrap());
        }
    }

    fn set_init_env(inner: &mut InnerKernelCmdlineManager, key: &str, value: &str) {
        let env = CString::new(format!("{}={}", key, value)).unwrap();
        if let Some(slot) = inner
            .init_envs
            .iter_mut()
            .find(|env| Self::cstring_key_matches_env(env, key))
        {
            *slot = env;
        } else {
            inner.init_envs.push(env);
        }
    }

    fn cstring_key_matches_env(env: &CString, key: &str) -> bool {
        let bytes = env.as_bytes();
        let key = key.as_bytes();
        bytes.len() > key.len() && bytes.starts_with(key) && bytes[key.len()] == b'='
    }

    fn default_initialize(&self) {
        KCMDLINE_PARAM_ARG.iter().for_each(|x| {
            if let KernelCmdlineParameter::Arg(v) = x {
                let state = unsafe { v.state.get_mut() };
                if !state.initialized {
                    state.value = v.default;
                    state.initialized = true;
                }
            }
            fence(Ordering::SeqCst);
        });

        KCMDLINE_PARAM_KV.iter().for_each(|x| {
            if let KernelCmdlineParameter::KV(v) = x {
                let state = unsafe { v.state.get_mut() };
                if !state.initialized {
                    state.value = Some(CString::new(v.default).unwrap());
                    state.initialized = true;
                }
            }
            fence(Ordering::SeqCst);
        });
    }

    pub fn last_bare_option_before_init_args(&self, names: &[&str]) -> Option<String> {
        let boot_params = boot_params().read();
        let mut last = None;

        for argument in self.split_args(boot_params.boot_cmdline_str()) {
            if argument == "--" {
                break;
            }

            let Some((node, option, value)) = self.split_arg(argument) else {
                continue;
            };
            if node.is_none() && value.is_none() && names.contains(&option) {
                last = Some(String::from(option));
            }
        }

        last
    }

    fn find_param(
        &self,
        node: Option<&str>,
        option: &str,
        param_typ: KCmdlineParamType,
    ) -> Option<&KernelCmdlineParameter> {
        let list = match param_typ {
            KCmdlineParamType::Arg => &KCMDLINE_PARAM_ARG,
            KCmdlineParamType::KV => &KCMDLINE_PARAM_KV,
            KCmdlineParamType::EarlyKV => &KCMDLINE_PARAM_EARLY_KV,
        };

        list.iter().find(|x| {
            Self::split_registered_param_name(x.name())
                .map(|(param_node, param_option)| match (node, param_node) {
                    (Some(node), Some(param_node)) => {
                        Self::cmdline_param_name_eq(node, param_node)
                            && Self::cmdline_param_name_eq(option, param_option)
                    }
                    (None, None) => Self::cmdline_param_name_eq(option, param_option),
                    _ => false,
                })
                .unwrap_or(false)
        })
    }

    fn split_registered_param_name(name: &str) -> Option<(Option<&str>, &str)> {
        let mut iter = name.splitn(2, '.');
        let v1 = iter.next().map(|v| v.trim());
        let v2 = iter.next().map(|v| v.trim());
        let v3 = iter.next().map(|v| v.trim());
        let v = [v1, v2, v3];

        let mut key_split_len = 0;
        v.iter().for_each(|x| {
            if x.is_some() {
                key_split_len += 1
            }
        });

        match key_split_len {
            1 => Some((None, v[0].unwrap())),
            2 => Some((Some(v[0].unwrap()), v[1].unwrap())),
            _ => None,
        }
    }

    fn cmdline_param_name_eq(a: &str, b: &str) -> bool {
        if a.len() != b.len() {
            return false;
        }

        a.bytes()
            .zip(b.bytes())
            .all(|(a, b)| a == b || matches!((a, b), (b'-', b'_') | (b'_', b'-')))
    }

    pub(crate) fn split_arg<'a>(
        &self,
        arg: &'a str,
    ) -> Option<(Option<&'a str>, &'a str, Option<&'a str>)> {
        let mut iter = arg.splitn(2, '=');
        let key = iter.next().unwrap();
        let value = iter.next();
        let value = value.map(|v| v.trim());
        if value.is_some() && iter.next().is_some() {
            log::warn!("cmdline: invalid argument: {}", arg);
            return None;
        }

        let mut iter = key.splitn(2, '.');
        let v1 = iter.next().map(|v| v.trim());
        let v2 = iter.next().map(|v| v.trim());
        let v3 = iter.next().map(|v| v.trim());
        let v = [v1, v2, v3];

        let mut key_split_len = 0;
        v.iter().for_each(|x| {
            if x.is_some() {
                key_split_len += 1
            }
        });

        let (node, option) = match key_split_len {
            1 => (None, v[0].unwrap()),
            2 => (Some(v[0].unwrap()), v[1].unwrap()),
            _ => {
                log::warn!("cmdline: invalid argument: {}", arg);
                return None;
            }
        };

        Some((node, option, value))
    }

    pub(crate) fn split_args<'a>(&self, cmdline: &'a str) -> impl Iterator<Item = &'a str> {
        // 是否在引号内
        let mut in_quote = false;
        cmdline.split(move |c: char| {
            if c == '"' {
                in_quote = !in_quote;
            }
            !in_quote && c.is_whitespace()
        })
    }
}
