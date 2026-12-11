// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::{marker::PhantomData, ops::DerefMut, ptr::NonNull};

use crate::{
    ScopedContext,
    atom::Atom,
    bytecode::{OpCode, OpCodeTemp, OpcodeFormat, opcode_info_intermediate, opcodes},
    context::ContextPtr,
    eval::EvalType,
    function::{
        BytecodeAttrs, ClosureVar, JSGlobalVar, JSVarDef, JSVarScope, push_vec_atom, push_vec_u8,
        push_vec_u16, push_vec_u32,
    },
    module::ModuleDef,
    parse::JSParseFunctionEnum,
    utils::read_from_ptr,
    value::JSValue,
};

use super::Label;

#[cfg(debug_assertions)]
#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct BytecodeDebugSetting {
    #[cfg(feature = "dump_bytecode")]
    /// 0: disabled, 1: dump instruction, 2: dump instruction and stack
    pub dump_run: u8,
}

#[derive(Debug)]
pub(crate) struct FunctionDef {
    pub(crate) ctx: ContextPtr,

    /// parent function def, null for root fd.
    pub(crate) parent: *mut FunctionDef,
    /// scope level of parent fd
    pub(crate) parent_scope_level: i32,
    /// 在父级常量池中的索引，-1表示无
    /// TODO: use Option<u16>
    pub(crate) parent_cpool_idx: i32,

    /// list of children function defs
    pub(crate) children: Vec<NonNull<FunctionDef>>,

    // TODO: use Option<EvalType>
    /// 是否是eval代码
    pub(crate) is_eval: bool,
    /// 仅当is_eval=true时有效
    pub(crate) eval_type: EvalType,

    /// 变量是否未在本地定义
    pub(crate) is_global_var: bool,
    /// 是否是函数表达式
    pub(crate) is_func_expr: bool,
    /// 是否拥有home object
    pub(crate) has_home_object: bool,

    pub(crate) attrs: BytecodeAttrs,

    /// 是否需要创建参数作用域
    pub(crate) has_parameter_expressions: bool,
    /// 严格模式指令
    pub(crate) has_use_strict: bool,
    /// 是否包含eval调用
    pub(crate) has_eval_call: bool,
    /// 是否可访问arguments绑定
    pub(crate) has_arguments_binding: bool,
    /// can access `this` binding?
    pub(crate) has_this_binding: bool,
    /// 是否在函数体内
    pub(crate) in_function_body: bool,

    pub(crate) func_type: JSParseFunctionEnum,
    pub(crate) func_name: Atom,

    /// constants pool (string, function, number）.
    pub(super) cpool: Vec<JSValue>,
    /// local variable definations
    pub(crate) vars: Vec<JSVarDef>,
    /// arguments defination list
    pub(crate) args: Vec<JSVarDef>,
    /// global vars defination list.
    pub(crate) global_vars: Vec<JSGlobalVar>,
    /// closure vars list
    pub(crate) closure_vars: Option<Vec<ClosureVar>>,
    /// global variable references (recorded at resolve time for var_ref encoding).
    /// These become the first N entries in BFuncPayload::closure_var_refs.
    pub(crate) global_var_refs: Vec<ClosureVar>,

    // 当前函数的变量索引
    pub(super) func_var_idx: Option<u16>,

    //
    // pseudo vars
    //
    /// `this`
    pub this_var_idx: Option<u16>,
    /// `new.target`
    pub new_target_var_idx: Option<u16>,
    /// `this.active_func`
    pub this_active_func_var_idx: Option<u16>,
    /// `home`
    pub home_object_var_idx: Option<u16>,
    /// `arguments` variable. could be Arguments or MappedArguments
    pub arguments_var_idx: Option<u16>,
    /// `arguments` in arg section
    pub arguments_arg_idx: Option<u16>,
    /// `<ret>`
    pub eval_ret_idx: Option<u16>,
    /// `<arg_var>`
    pub arg_var_object_idx: Option<u16>,
    /// `<var>`
    pub var_object_idx: Option<u16>,

    /// scopes stack
    pub scopes: Vec<JSVarScope>,
    /// scope level of self function def
    pub scope_level: i32,
    /// the starting index to retrive chain of variable defs since this scope.
    pub scope_first: i32,

    /// scope for function body, should be 1 after setup.
    pub body_scope: i32,

    /// 字节码缓冲区.
    /// SAFETY: 有些指令中包含Atom ID，此时Atom为悬空状态，直接清空此缓存会导致Atom泄漏。
    /// 所以，销毁此缓冲前，必须释放涉及的Atom ID.
    pub byte_code: Vec<u8>,
    /// -1 if no last opcode
    pub last_opcode_pos: i32,

    /// Number of inline-cache sites (GET_FIELD_IC / GET_FIELD2_IC) emitted.
    /// Used at bytecode finalization (create_bytecode) to size the cache array.
    #[cfg(feature = "inline_cache")]
    pub(crate) inline_cache_count: u16,

    /// 最后操作码行号
    pub last_opcode_line_num: i32,
    /// 最后操作码列号（字节列）
    pub last_opcode_line_pos: u32,

    pub label_slots: Vec<Label>,

    /// raw pointer to top break entry chain.
    /// this pointer does not take ownership of block env.
    pub top_break: *mut BlockEnv,

    /// line number capacity
    pub line_number_slots_cap: usize,
    /// line number slots
    pub line_number_slots: Vec<LineNumberSlot>,

    /// last line number
    pub line_number_last: i32,
    /// the PC associated to last line number
    pub line_number_last_pc: u32,

    /// file name
    pub filename: Atom,
    /// source code (utf-8 encoded)
    pub source: Option<String>,
    /// current line number
    pub line_num: i32,
    /// pc到行号的映射表
    pub pc2line: Option<Vec<u8>>,

    /// 模块定义（解析模块时非空）
    pub module: Option<ModuleDef>,

    /// 是否包含await（用于模块eval）
    pub has_await: bool,

    #[cfg(debug_assertions)]
    pub(crate) debug: BytecodeDebugSetting,
}

// TODO: FunctionDef should be tracable?
// impl GcTrace for JSFuntionDef {
//     // TODO
// }

impl Drop for FunctionDef {
    fn drop(&mut self) {
        self.finalize();
    }
}

impl FunctionDef {
    /// alloc a function def, and initialize it.
    fn new_internal(
        ctx: &mut ScopedContext,
        is_eval: bool,
        is_func_expr: bool,
        filename: &str,
        line_num: i32,
    ) -> Result<Box<Self>, i32> {
        let filename = Atom::intern_str(ctx, filename)?;

        let o = Self {
            ctx: ctx.ctx_ptr,
            parent: std::ptr::null_mut(),
            parent_cpool_idx: -1,
            parent_scope_level: 0,
            children: Vec::with_capacity(16),
            attrs: BytecodeAttrs::default(),

            is_eval,
            eval_type: EvalType::Global,
            is_global_var: false,
            is_func_expr,
            has_home_object: false,

            has_parameter_expressions: false,
            has_use_strict: false,
            has_eval_call: false,
            has_arguments_binding: false,
            has_this_binding: false,
            in_function_body: false,
            func_type: JSParseFunctionEnum::JS_PARSE_FUNC_STATEMENT,
            func_name: Atom::NULL,

            cpool: Vec::new(),
            vars: Vec::new(),
            args: Vec::new(),
            global_vars: Vec::new(),

            func_var_idx: None,
            this_var_idx: None,
            new_target_var_idx: None,
            this_active_func_var_idx: None,
            home_object_var_idx: None,
            arguments_var_idx: None,
            arguments_arg_idx: None,
            eval_ret_idx: None,
            arg_var_object_idx: None,
            var_object_idx: None,
            scope_level: 0,
            scope_first: -1,
            scopes: {
                // scope stack: initialized with one default scope 0
                let mut arr = Vec::<JSVarScope>::new();
                arr.try_reserve_exact(4).map_err(|_| -1)?;
                arr.push(JSVarScope {
                    first: -1,
                    parent: -1,
                });
                arr
            },
            body_scope: -1,

            byte_code: Vec::with_capacity(128),
            last_opcode_pos: -1,
            last_opcode_line_num: line_num,
            last_opcode_line_pos: 0,

            #[cfg(feature = "inline_cache")]
            inline_cache_count: 0,

            label_slots: Vec::new(),

            top_break: std::ptr::null_mut(),
            closure_vars: None,
            global_var_refs: Vec::new(),

            line_number_slots: Vec::new(),
            line_number_slots_cap: 0,
            line_number_last: 0,
            line_number_last_pc: 0,

            filename,
            line_num,
            pc2line: None,
            source: None,

            module: None,
            has_await: false,

            #[cfg(debug_assertions)]
            debug: BytecodeDebugSetting::default(),
        };

        Ok(Box::new(o))
    }

    /// create function def and attach to parent-child chain
    pub(crate) fn new(
        ctx: &mut ScopedContext,
        parent: *mut FunctionDef,
        is_eval: bool,
        is_func_expr: bool,
        filename: &str,
        line_num: i32,
    ) -> Result<Box<Self>, i32> {
        debug_assert!(line_num >= 0);

        let mut fd = Self::new_internal(ctx, is_eval, is_func_expr, filename, line_num)?;

        if !parent.is_null() {
            let up = unsafe { &mut *parent };

            fd.parent = parent;
            fd.parent_scope_level = up.scope_level;
            fd.attrs.exec_mode = up.attrs.exec_mode;

            if up.children.len() == up.children.capacity() {
                up.children.try_reserve(8).map_err(|_| {
                    ctx.with_current_scope(|mut s| s.throw_out_of_memory());
                    -1
                })?;
            }

            up.children.push(NonNull::from(fd.deref_mut()));
        }

        Ok(fd)
    }

    /// update label ref count by delta. returns updated ref count.
    pub(crate) fn update_label_ref_count(&mut self, label: u32, delta: i32) -> i32 {
        debug_assert!(
            label < self.label_slots.len() as u32,
            "label={label}, count={}",
            self.label_slots.len()
        );

        let lb = self.label_slots.get_mut(label as usize).unwrap();
        lb.ref_count += delta;
        debug_assert!(lb.ref_count >= 0);

        lb.ref_count
    }

    /// the pc2line table gives a line number for each PC value
    pub fn add_pc2line_info(&mut self, pc: u32, line_num: i32, line_pos: u32) {
        if self.line_number_slots.len() < self.line_number_slots_cap
            && pc >= self.line_number_last_pc
            && line_num != self.line_number_last
        {
            self.line_number_slots.push(LineNumberSlot {
                pc,
                line_num,
                line_pos,
            });
            self.line_number_last_pc = pc;
            self.line_number_last = line_num;
        }
    }

    #[cfg(feature = "dump_bytecode")]
    pub fn dump_bytecode(&self, ctx: &mut crate::context::ScopedContext, pass: i32) {
        use crate::vm_stack::ExecMode;

        if !self.attrs.exec_mode.contains(ExecMode::STRIP) {
            println!("pass {pass}");

            crate::bytecode::dump_opcodes(
                ctx,
                pass,
                self.byte_code.as_slice(),
                self.args.as_slice(),
                self.vars.as_slice(),
                self.closure_vars.as_deref().unwrap_or(&[]),
                self.global_var_refs.as_slice(),
                self.cpool.as_slice(),
                self.source.as_deref(),
                self.line_num as _,
                self.label_slots.as_slice(),
                None,
            );

            println!();
        }
    }

    fn finalize(&mut self) {
        // drop child function defs
        for sub in self.children.drain(..) {
            let _ = unsafe { Box::from_raw(sub.as_ptr()) };
        }

        // ensure `self` function def does not exist in parent's child_list
        if let Some(up) = unsafe { self.parent.as_mut() } {
            up.children.retain(|f| !std::ptr::eq(f.as_ptr(), self));
        }

        // check parent's child_list
        // #[cfg(debug_assertions)]
        // if let Some(up) = unsafe { self.parent.as_ref() } {
        //     debug_assert!(
        //         !up.child_list.iter().any(|f| std::ptr::eq(f.as_ptr(), self)),
        //         "the dropped function def must have been removed from its parent's child_list"
        //     );
        // }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LineNumberSlot {
    pub pc: u32,
    pub line_num: i32,
    pub line_pos: u32,
}

pub struct BlockEnv {
    pub prev: *mut BlockEnv,

    /// JS_ATOM_NULL for none.
    /// this field don't require ownership of atom,
    /// do not clone the atom for this field.
    pub label_name: Atom,

    /// Additional label names attached to the same statement (a label set,
    /// e.g. `a: b: for (...)`): `continue`/`break` may target any of them.
    /// Points into the parser's label list, valid while the entry is on stack.
    pub label_aliases: *const Atom,
    pub label_alias_count: u32,

    /// -1 if none
    pub label_break: i32,
    /// -1 if none
    pub label_cont: i32,
    /// -1 if none
    pub label_finally: i32,

    /// number of stack elements to drop
    pub drop_count: i32,
    pub scope_level: i32,
    pub has_iterator: bool,
}

impl BlockEnv {
    /// A break entry carrying `labels` as its label set: the last label is the
    /// main name, all of them (including it) are aliases. `labels` must outlive
    /// the entry (the aliases field borrows its storage). Callers fill in the
    /// target labels / drop count via struct update syntax.
    #[inline]
    pub(crate) fn from_labels(labels: &[Atom]) -> Self {
        Self {
            label_name: labels.last().copied().unwrap_or(Atom::NULL),
            label_aliases: labels.as_ptr(),
            label_alias_count: labels.len() as u32,
            ..Default::default()
        }
    }

    /// whether `label` names this entry (its main name or one of its aliases).
    #[inline]
    pub fn matches_label(&self, label: Atom) -> bool {
        if self.label_name == label {
            return true;
        }
        if self.label_alias_count != 0 && !self.label_aliases.is_null() {
            let aliases = unsafe {
                std::slice::from_raw_parts(self.label_aliases, self.label_alias_count as usize)
            };
            return aliases.contains(&label);
        }
        false
    }
}

impl Default for BlockEnv {
    fn default() -> Self {
        Self {
            prev: std::ptr::null_mut(),
            label_name: Atom::NULL,

            label_aliases: std::ptr::null(),
            label_alias_count: 0,

            label_break: -1,
            label_cont: -1,
            label_finally: -1,

            drop_count: 0,
            scope_level: 0,
            has_iterator: false,
        }
    }
}

pub(super) fn get_label_pos(s: &FunctionDef, mut label: i32) -> i32 {
    let mut pos: i32 = 0;

    for _ in 0..20 {
        pos = s.label_slots[label as usize].pos;
        loop {
            let op = s.byte_code[pos as usize];
            match op {
                opcodes::op_line_num | opcodes::op_label => {
                    pos += opcode_info_intermediate(op).size as i32;
                    continue;
                }
                opcodes::OP_goto => {
                    label =
                        unsafe { read_from_ptr::<i32>(s.byte_code.as_ptr().add(pos as usize + 1)) };
                }
                _ => {
                    return pos;
                }
            }
            break;
        }
    }

    pos
}

pub(super) fn skip_dead_code(
    s: &mut FunctionDef,
    bc_buf: *const u8,
    bc_len: usize,
    pos: usize,
    linep: *mut i32,
) -> usize {
    let mut current_pos = pos;

    while current_pos < bc_len {
        let op = unsafe { *bc_buf.add(current_pos) };
        let oi = opcode_info_intermediate(op);
        let len = oi.size;

        if op == opcodes::op_line_num {
            unsafe {
                *linep = read_from_ptr::<i32>(bc_buf.add(current_pos + 1));
            }
        } else if op == opcodes::op_label {
            unsafe {
                let label = read_from_ptr::<u32>(bc_buf.add(current_pos + 1));
                if s.update_label_ref_count(label, 0) > 0 {
                    break;
                }

                debug_assert!(s.label_slots[label as usize].pending_relocs.is_empty());
            }

            // if false {
            //     if !(*s)
            //         .label_slots
            //         .offset(label as isize)
            //         .first_reloc
            //         .is_null()
            //     {
            //         println!(
            //             "line {}: unreferenced label {}:{} has relocations",
            //             *linep,
            //             label,
            //             (*(*s).label_slots.offset(label as isize)).pos2
            //         );
            //     }
            // }
        } else {
            // XXX: output a warning for unreachable code?

            match oi.fmt {
                OpcodeFormat::LABEL | OpcodeFormat::LABEL_U16 => unsafe {
                    let label = read_from_ptr::<u32>(bc_buf.add(current_pos + 1));
                    s.update_label_ref_count(label, -1);
                },
                f @ (OpcodeFormat::ATOM_LABEL_U8
                | OpcodeFormat::ATOM_LABEL_U16
                | OpcodeFormat::ATOM
                | OpcodeFormat::ATOM_U8
                | OpcodeFormat::ATOM_U16) => unsafe {
                    if matches!(
                        f,
                        OpcodeFormat::ATOM_LABEL_U8 | OpcodeFormat::ATOM_LABEL_U16
                    ) {
                        let label = read_from_ptr::<u32>(bc_buf.add(current_pos + 5));
                        s.update_label_ref_count(label, -1);
                    }

                    // Note: instruction with atom holds an atom refcount.
                    // must free atom before emilinate these instructions.
                    // Atom::free(read_from_ptr::<u32>(bc_buf.add(current_pos + 1)));
                },
                _ => {}
            }
        }

        current_pos += len as usize;
    }

    current_pos
}

pub fn get_loc_or_ref(bc: &mut Vec<u8>, is_ref: bool, idx: u16) {
    // if the field is not initialized, the error is catched when accessing it
    push_vec_u8(
        bc,
        if is_ref {
            opcodes::OP_get_var_ref
        } else {
            opcodes::OP_get_loc
        },
    );
    push_vec_u16(bc, idx);
}

pub(super) fn instantiate_hoisted_definitions(
    _: &mut ScopedContext,
    s: &mut FunctionDef,
    bc: &mut Vec<u8>,
) -> Result<(), i32> {
    // For direct eval: closure_vars must exist when global_vars is non-empty.
    // This is guaranteed by add_closure_variables (eval.rs) which populates
    // closure_vars for all direct evals during compilation.
    debug_assert!(
        s.eval_type != EvalType::Direct || s.global_vars.is_empty() || s.closure_vars.is_some(),
        "direct eval with global_vars requires closure_vars for variable matching"
    );

    // add the hoisted functions in arguments and local variables
    for (i, vd) in s.args.iter().enumerate() {
        if vd.func_pool_idx >= 0 {
            push_vec_u8(bc, OpCode::FCLOSURE as u8);
            push_vec_u32(bc, vd.func_pool_idx as u32);

            push_vec_u8(bc, OpCode::PUT_ARG as u8);
            push_vec_u16(bc, i as u16);
        }
    }

    for (i, vd) in s.vars.iter().enumerate() {
        if vd.scope_level == 0 && vd.func_pool_idx >= 0 {
            push_vec_u8(bc, OpCode::FCLOSURE as u8);
            push_vec_u32(bc, vd.func_pool_idx as u32);

            push_vec_u8(bc, OpCode::PUT_LOC as u8);
            push_vec_u16(bc, i as _);
        }
    }

    let mut label_next: Option<u32> = None;

    // the module global variables must be initialized before
    // evaluating the module so that the exported functions are
    // visible if there are cyclic module references
    if s.module.is_some() {
        let l = s
            .add_label()
            .expect("TODO: unhandled create label exception");
        label_next.replace(l);

        // if 'this' is true, initialize the global variables and return
        push_vec_u8(bc, OpCode::PUSH_THIS as u8);
        push_vec_u8(bc, OpCode::IF_FALSE as u8);
        push_vec_u32(bc, l);

        s.update_label_ref_count(l, 1);
    }

    // add the global variables (only happens if FunctionDef::is_global_var is true)
    let global_vars: Vec<_> = std::mem::take(&mut s.global_vars);
    for hf in global_vars {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum ClosureKind {
            PutVar,
            DefineField,
            PutVarRef,
        }

        let mut closure_kind = ClosureKind::PutVar;
        let mut force_init = hf.force_init();
        let mut idx = 0;
        let mut var_ref_idx: u16 = 0; // for PutVar global var ref (VAR_REF operand)

        // we are in an eval, so the closure contains all the enclosing variables.
        // If the outer function has a variable environment, create a property for the variable there
        if let Some(cvars) = s.closure_vars.as_ref() {
            for (i, cv) in cvars.iter().enumerate() {
                idx = i;
                match cv.var_name {
                    n if n == hf.var_name => {
                        closure_kind = ClosureKind::PutVarRef;
                        force_init = false;
                        break;
                    }
                    Atom::CONST__var_ | Atom::CONST__arg_var_ => {
                        push_vec_u8(bc, OpCode::GET_VAR_REF as u8);
                        push_vec_u16(bc, i as u16);
                        closure_kind = ClosureKind::DefineField;
                        force_init = true;
                        break;
                    }
                    _ => {}
                }
            }

            // Note: not all global vars have a matching closure var.
            // For example, `var static` in eval introduces a NEW variable
            // that doesn't exist in the enclosing scope. In that case,
            // closure_kind stays as PutVar and the code falls through
            // to the global var declaration path below.
        }

        if closure_kind == ClosureKind::PutVar {
            let is_func = hf.cpool_idx >= 0 && !hf.is_lexical();
            // Register a global variable declaration that will be
            // materialized at closure-creation time
            var_ref_idx = s.get_or_add_global_var_ref_decl(
                hf.var_name,
                hf.is_lexical(),
                hf.is_const(),
                is_func,
            );

            if is_func {
                // Function declaration: create function object and store via PUT_VAR.
                // The property on the global object is created at closure-creation time.
                push_vec_u8(bc, OpCode::FCLOSURE as u8);
                push_vec_u32(bc, hf.cpool_idx as u32);

                push_vec_u8(bc, OpCode::PUT_VAR as u8);
                push_vec_u16(bc, var_ref_idx);

                continue; // next global var
            } else {
                // Var/let/const: no inline opcode needed — declaration
                // happens at closure-creation time via is_global_decl flag.
            }
        }

        if hf.cpool_idx >= 0 || force_init {
            if hf.cpool_idx >= 0 {
                push_vec_u8(bc, OpCode::FCLOSURE as u8);
                push_vec_u32(bc, hf.cpool_idx as u32);
                if hf.var_name == Atom::CONST__default_ {
                    // set default export function name
                    push_vec_u8(bc, OpCode::SET_NAME as u8);
                    push_vec_atom(bc, Atom::CONST_default);
                }
            } else {
                push_vec_u8(bc, OpCode::UNDEFINED as u8);
            }

            match closure_kind {
                ClosureKind::PutVar => {
                    // XXX: Check if variable is writable and enumerable
                    push_vec_u8(bc, OpCode::PUT_VAR as u8);
                    push_vec_u16(bc, var_ref_idx);
                }
                ClosureKind::DefineField => {
                    push_vec_u8(bc, OpCode::DEFINE_FIELD as u8);
                    push_vec_atom(bc, hf.var_name);
                    push_vec_u8(bc, OpCode::DROP as u8);
                }
                ClosureKind::PutVarRef => {
                    push_vec_u8(bc, OpCode::PUT_VAR_REF as u8);
                    push_vec_u16(bc, idx as u16);
                }
            }
        }
    }

    if s.module.is_some() {
        let l = label_next.unwrap();
        push_vec_u8(bc, OpCode::RETURN_UNDEF as u8);
        push_vec_u8(bc, OpCodeTemp::LABEL as u8);
        push_vec_u32(bc, l);
        s.label_slots[l as usize].pos2 = bc.len() as i32;
    }

    debug_assert!(s.global_vars.is_empty());
    Ok(())
}

pub(crate) struct FunctionDefParentIter<'a> {
    cur_fd: *const FunctionDef,
    _mark: PhantomData<&'a ()>,
}

impl<'a> Iterator for FunctionDefParentIter<'a> {
    type Item = &'a FunctionDef;

    fn next(&mut self) -> Option<Self::Item> {
        if !self.cur_fd.is_null() {
            let fd = self.cur_fd;
            if let Some(up) = unsafe { self.cur_fd.as_ref().map(|x| x.parent) } {
                self.cur_fd = up;
            }
            Some(unsafe { fd.as_ref().unwrap() })
        } else {
            None
        }
    }
}

impl FunctionDef {
    /// iterate over parent function def chain.
    pub fn parent_iter<'a>(&self, include_self: bool) -> FunctionDefParentIter<'a> {
        if include_self {
            FunctionDefParentIter {
                cur_fd: self as *const Self,
                _mark: PhantomData,
            }
        } else {
            let p = self.parent;
            if !p.is_null() {
                debug_assert_eq!(self.parent_scope_level, unsafe { (*p).scope_level });
                FunctionDefParentIter {
                    cur_fd: p,
                    _mark: PhantomData,
                }
            } else {
                FunctionDefParentIter {
                    cur_fd: std::ptr::null(),
                    _mark: PhantomData,
                }
            }
        }
    }
}
