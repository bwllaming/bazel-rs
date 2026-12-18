/*
 * Copyright 2019 The Starlark in Rust Authors.
 * Copyright (c) Facebook, Inc. and its affiliates.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     https://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

// Modified for native Bazel 9.3 function repr compatibility; see vendor provenance.
// Modified for Bazel 9.3's rejection of recursive calls (`function 'NAME' called
// recursively`, net/starlark/java/eval/StarlarkFunction.java:571-574); see vendor provenance.
// Modified (bazel-rs): portable `def` and `lambda` values ([`PortableDef`]: a frozen
// function taken apart and instantiated again from its module's compiled code in
// another process, the analysis snapshot's Args `map_each`); see vendor provenance.
// Modified (bazel-rs, mem5): the instances after the first of a `def`/`lambda` without default
// values share one parameter list (`DefInfo::shared_parameters`, `DefGen::parameters()`); see vendor provenance.

//! Implementation of `def`.

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::fmt;
use std::fmt::Write;
use std::ptr;

use allocative::Allocative;
use derivative::Derivative;
use derive_more::Display;
use dupe::Dupe;
use starlark_derive::NoSerialize;
use starlark_derive::StarlarkPagable;
use starlark_derive::VisitSpanMut;
use starlark_derive::starlark_value;
use starlark_map::StarlarkHasher;
use starlark_syntax::eval_exception::EvalException;
use starlark_syntax::slice_vec_ext::SliceExt;
use starlark_syntax::syntax::def::DefParam;
use starlark_syntax::syntax::def::DefParamIndices;
use starlark_syntax::syntax::def::DefParamKind;
use starlark_syntax::syntax::def::DefParams;

use crate as starlark;
use crate::any::ProvidesStaticType;
use crate::codemap::CodeMap;
use crate::codemap::FileSpan;
use crate::codemap::Spanned;
use crate::collections::Hashed;
use crate::const_frozen_string;
use crate::docs::DocFunction;
use crate::docs::DocItem;
use crate::docs::DocMember;
use crate::docs::DocString;
use crate::docs::DocStringKind;
use crate::environment::FrozenModuleData;
use crate::environment::Globals;
use crate::eval::Arguments;
use crate::eval::bc::bytecode::Bc;
use crate::eval::bc::frame::alloca_frame;
use crate::eval::compiler::Compiler;
use crate::eval::compiler::def_inline::InlineDefBody;
use crate::eval::compiler::def_inline::inline_def_body;
use crate::eval::compiler::error::CompilerInternalError;
use crate::eval::compiler::expr::ExprCompiled;
use crate::eval::compiler::opt_ctx::OptCtx;
use crate::eval::compiler::scope::Captured;
use crate::eval::compiler::scope::ScopeId;
use crate::eval::compiler::scope::payload::CstAssignIdent;
use crate::eval::compiler::scope::payload::CstParameter;
use crate::eval::compiler::scope::payload::CstPayload;
use crate::eval::compiler::scope::payload::CstStmt;
use crate::eval::compiler::scope::payload::CstTypeExpr;
use crate::eval::compiler::span::IrSpanned;
use crate::eval::compiler::stmt::OptimizeOnFreezeContext;
use crate::eval::compiler::stmt::StmtCompileContext;
use crate::eval::compiler::stmt::StmtsCompiled;
use crate::eval::runtime::arguments::ArgumentsImpl;
use crate::eval::runtime::arguments::ResolvedArgName;
use crate::eval::runtime::evaluator::Evaluator;
use crate::eval::runtime::frame_span::FrameSpan;
use crate::eval::runtime::frozen_file_span::FrozenFileSpan;
use crate::eval::runtime::params::spec::ParametersSpec;
use crate::eval::runtime::profile::instant::ProfilerInstant;
use crate::eval::runtime::slots::LocalSlotId;
use crate::eval::runtime::slots::LocalSlotIdCapturedOrNot;
use crate::pagable::StarlarkPagable;
use crate::register_starlark_any;
use crate::starlark_complex_values;
use crate::static_starlark_value;
use crate::typing::ParamSpec;
use crate::typing::Ty;
use crate::typing::callable_param::ParamIsRequired;
use crate::util::arc_str::ArcStr;
use crate::values::Freeze;
use crate::values::FreezeResult;
use crate::values::Freezer;
use crate::values::FrozenHeap;
use crate::values::FrozenStringValue;
use crate::values::FrozenValue;
use crate::values::Heap;
use crate::values::StarlarkValue;
use crate::values::Trace;
use crate::values::Tracer;
use crate::values::Value;
use crate::values::ValueLike;
use crate::values::any::AtomicFrozenAnyValueOption;
use crate::values::any::FrozenAnyValue;
use crate::values::function::FUNCTION_TYPE;
use crate::values::types::any_array::AnyArray;
use crate::values::types::any_array::FrozenAnyArray;
use crate::values::typing::type_compiled::compiled::TypeCompiled;

static_starlark_value!(VALUE_EMPTY_PARAMETER_CAPTURES: AnyArray<LocalSlotId> = AnyArray::empty());

#[derive(thiserror::Error, Debug)]
enum DefError {
    #[error("Function has no type, while function was compiled with return type (internal error)")]
    CheckReturnTypeNoType,
    /// Modified: Bazel's text (StarlarkFunction.java:571-574).
    #[error("function '{0}' called recursively")]
    CalledRecursively(String),
}

/// Store frozen `StmtCompiled`.
/// This is initialized in `post_freeze`.
struct StmtCompiledCell {
    cell: UnsafeCell<Bc>,
}

unsafe impl<'v> Trace<'v> for StmtCompiledCell {
    fn trace(&mut self, _: &Tracer<'v>) {
        // Bytecode contains only frozen values.
    }
}

unsafe impl Sync for StmtCompiledCell {}
unsafe impl Send for StmtCompiledCell {}

impl StmtCompiledCell {
    fn new() -> StmtCompiledCell {
        StmtCompiledCell {
            cell: UnsafeCell::new(Bc::default()),
        }
    }

    /// This function is unsafe if other thread is executing the stmt.
    unsafe fn set(&self, value: Bc) {
        unsafe {
            ptr::drop_in_place(self.cell.get());
            ptr::write(self.cell.get(), value);
        }
    }

    fn get(&self) -> &Bc {
        unsafe { &*self.cell.get() }
    }
}

#[derive(Clone, Debug, VisitSpanMut, StarlarkPagable)]
pub(crate) struct ParameterName {
    pub(crate) name: String,
    captured: Captured,
}

#[derive(Clone, Debug, VisitSpanMut, StarlarkPagable)]
#[starlark_pagable(bound = "T: StarlarkPagable")]
pub(crate) enum ParameterCompiled<T> {
    Normal(
        /// Name.
        ParameterName,
        /// Type.
        Option<TypeCompiled<FrozenValue>>,
        /// Default value.
        Option<T>,
    ),
    Args(ParameterName, Option<TypeCompiled<FrozenValue>>),
    KwArgs(ParameterName, Option<TypeCompiled<FrozenValue>>),
}

impl<T> ParameterCompiled<T> {
    pub(crate) fn map_expr<U>(&self, f: impl FnMut(&T) -> U) -> ParameterCompiled<U> {
        match self {
            ParameterCompiled::Normal(n, o, t) => {
                ParameterCompiled::Normal(n.clone(), *o, t.as_ref().map(f))
            }
            ParameterCompiled::Args(n, o) => ParameterCompiled::Args(n.clone(), *o),
            ParameterCompiled::KwArgs(n, o) => ParameterCompiled::KwArgs(n.clone(), *o),
        }
    }

    pub(crate) fn accepts_positional(&self) -> bool {
        match self {
            ParameterCompiled::Normal(..) => true,
            _ => false,
        }
    }

    pub(crate) fn captured(&self) -> Captured {
        self.name_ty().0.captured
    }

    pub(crate) fn name_ty(&self) -> (&ParameterName, Option<TypeCompiled<FrozenValue>>) {
        match self {
            Self::Normal(n, t, _) => (n, *t),
            Self::Args(n, t) => (n, *t),
            Self::KwArgs(n, t) => (n, *t),
        }
    }

    pub(crate) fn has_type(&self) -> bool {
        match self.name_ty() {
            (_, Some(_)) => true,
            _ => false,
        }
    }

    pub(crate) fn ty(&self) -> Ty {
        match self.name_ty() {
            (_, Some(t)) => t.as_ty().clone(),
            (_, None) => Ty::any(),
        }
    }

    pub(crate) fn required(&self) -> ParamIsRequired {
        match self {
            ParameterCompiled::Normal(_, _, None) => ParamIsRequired::Yes,
            ParameterCompiled::Normal(_, _, Some(_)) => ParamIsRequired::No,
            ParameterCompiled::Args(..) => ParamIsRequired::No,
            ParameterCompiled::KwArgs(..) => ParamIsRequired::No,
        }
    }

    pub(crate) fn is_star_or_star_star(&self) -> bool {
        matches!(
            self,
            ParameterCompiled::Args(_, _) | ParameterCompiled::KwArgs(_, _)
        )
    }
}

#[derive(Debug, Clone, VisitSpanMut, StarlarkPagable)]
#[starlark_pagable(bound = "T: StarlarkPagable")]
pub(crate) struct ParametersCompiled<T> {
    pub(crate) params: Vec<IrSpanned<ParameterCompiled<T>>>,
    #[starlark_pagable(pagable)]
    pub(crate) indices: DefParamIndices,
}

impl<T> ParametersCompiled<T> {
    /// How many expressions this parameters references (default values and types).
    pub(crate) fn count_exprs(&self) -> u32 {
        let mut count = 0;
        for p in &self.params {
            p.map_expr(|_e| count += 1);
        }
        count
    }

    /// How many parameter variables?
    pub(crate) fn count_param_variables(&self) -> u32 {
        self.params.len().try_into().unwrap()
    }

    /// Any parameter has type annotation?
    pub(crate) fn has_types(&self) -> bool {
        self.params.iter().any(|p| p.has_type())
    }

    /// Has `*args` or `*kwargs` parameter? `*` is fine.
    pub(crate) fn has_args_or_kwargs(&self) -> bool {
        self.params.iter().any(|p| {
            matches!(
                p.node,
                ParameterCompiled::Args(..) | ParameterCompiled::KwArgs(..)
            )
        })
    }

    pub(crate) fn parameter_captures(&self) -> Vec<LocalSlotId> {
        self.params
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                if p.captured() == Captured::Yes {
                    Some(LocalSlotId(i as u32))
                } else {
                    None
                }
            })
            .collect()
    }

    pub(crate) fn to_ty_params(&self) -> ParamSpec {
        ParamSpec::new_parts(
            self.indices.pos_only().map(|i| {
                let p = &self.params[i].node;
                (p.required(), p.ty())
            }),
            self.indices.pos_or_named().map(|i| {
                let p = &self.params[i].node;
                (
                    ArcStr::from(p.name_ty().0.name.as_str()),
                    p.required(),
                    p.ty(),
                )
            }),
            self.indices.args.map(|i| {
                let p = &self.params[i as usize].node;
                p.ty()
            }),
            self.indices.named_only(self.params.len()).map(|i| {
                let p = &self.params[i].node;
                (
                    ArcStr::from(p.name_ty().0.name.as_str()),
                    p.required(),
                    p.ty(),
                )
            }),
            self.indices.kwargs.map(|i| {
                let p = &self.params[i as usize].node;
                p.ty()
            }),
        )
        // TODO(nga): do not unwrap.
        .unwrap()
    }
}

/// Copy local variable slot to nested function.
#[derive(
    Debug,
    Clone,
    Dupe,
    pagable::Pagable,
    starlark_derive::StarlarkPagableViaPagable
)]
pub(crate) struct CopySlotFromParent {
    /// Slot in the outer function.
    pub(crate) parent: LocalSlotIdCapturedOrNot,
    /// Slot in the nested function.
    pub(crate) child: LocalSlotIdCapturedOrNot,
}

/// Static info for `def`, `lambda` or module.
#[derive(Derivative, Display, StarlarkPagable)]
#[derivative(Debug)]
#[display("DefInfo")]
pub(crate) struct DefInfo {
    pub(crate) name: FrozenStringValue,
    /// Span of function signature.
    pub(crate) signature_span: FrozenFileSpan,
    /// Modified: Bazel's function location (`Resolver.Function.getLocation`):
    /// the `def` identifier, or the start of a `lambda` expression.
    pub(crate) identifier_span: FrozenFileSpan,
    /// Indices of parameters, which are captured in nested defs.
    parameter_captures: FrozenAnyArray<LocalSlotId>,
    /// Type of this function, for the typechecker.
    #[starlark_pagable(pagable)]
    ty: Ty,
    /// Codemap of the file where the function is declared.
    pub(crate) codemap: FrozenAnyValue<CodeMap>,
    /// The raw docstring pulled out of the AST.
    pub(crate) docstring: Option<String>,
    /// Slots this scope uses, including for parameters and `parent`.
    /// Indexed by [`LocalSlotId`], values are variable names.
    pub(crate) used: FrozenAnyArray<FrozenStringValue>,
    /// Slots to copy from the parent.
    /// Module-level identifiers are not copied over, to avoid excess copying.
    pub(crate) parent: FrozenAnyArray<CopySlotFromParent>,
    /// Statement compiled for non-frozen def.
    #[derivative(Debug = "ignore")]
    stmt_compiled: Bc,
    // The compiled expression for the body of this definition, to be run
    // after the parameters are evaluated.
    #[derivative(Debug = "ignore")]
    body_stmts: StmtsCompiled,
    /// How to compile the statement on freeze.
    stmt_compile_context: StmtCompileContext,
    /// Function can be inlined.
    pub(crate) inline_def_body: Option<InlineDefBody>,
    /// Globals captured during function or module creation.
    /// Only needed for debugger evaluation.
    pub(crate) globals: FrozenAnyValue<Globals>,
    /// Modified (bazel-rs, mem5): the parameter list of a `def` or `lambda`
    /// none of whose parameters has a default value, built at its second
    /// instance (`InstrDefImpl`; the first builds its own, as each instance
    /// did before): the later instances share it ([`DefGen::parameters`]).
    /// A function made once (a top-level `def`) never fills it. Not saved by
    /// the pagable serialization (a frozen `def` holds its own list).
    #[derivative(Debug = "ignore")]
    #[starlark_pagable(skip)]
    pub(crate) shared_parameters: std::sync::OnceLock<Box<ParametersSpec<FrozenValue>>>,
    /// Modified (bazel-rs, mem5): an instance was made (`InstrDefImpl`).
    #[derivative(Debug = "ignore")]
    #[starlark_pagable(skip)]
    pub(crate) instantiated: std::sync::atomic::AtomicBool,
}

impl DefInfo {
    pub(crate) fn for_module(
        codemap: FrozenAnyValue<CodeMap>,
        local_names: FrozenAnyArray<FrozenStringValue>,
        parent: FrozenAnyArray<CopySlotFromParent>,
        globals: FrozenAnyValue<Globals>,
    ) -> DefInfo {
        DefInfo {
            name: const_frozen_string!("<module>"),
            signature_span: FrozenFileSpan::default(),
            identifier_span: FrozenFileSpan::default(),
            parameter_captures: VALUE_EMPTY_PARAMETER_CAPTURES.unpack(),
            ty: Ty::any(),
            codemap,
            docstring: None,
            used: local_names,
            parent,
            stmt_compiled: Bc::default(),
            body_stmts: StmtsCompiled::empty(),
            stmt_compile_context: StmtCompileContext::default(),
            inline_def_body: None,
            globals,
            shared_parameters: std::sync::OnceLock::new(),
            instantiated: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

#[derive(Clone, Debug, VisitSpanMut, StarlarkPagable)]
pub(crate) struct DefCompiled {
    pub(crate) function_name: String,
    pub(crate) params: ParametersCompiled<IrSpanned<ExprCompiled>>,
    pub(crate) return_type: Option<TypeCompiled<FrozenValue>>,
    pub(crate) info: FrozenAnyValue<DefInfo>,
}

impl Compiler<'_, '_, '_, '_> {
    fn parameter_name(&mut self, ident: &CstAssignIdent) -> ParameterName {
        let binding_id = ident.payload.expect("no binding for parameter");
        let binding = self.scope_data.get_binding(binding_id);
        ParameterName {
            name: ident.node.ident.clone(),
            captured: binding.captured,
        }
    }

    fn parameter(
        &mut self,
        x: &Spanned<DefParam<'_, CstPayload>>,
    ) -> Result<IrSpanned<ParameterCompiled<IrSpanned<ExprCompiled>>>, CompilerInternalError> {
        let span = FrameSpan::new(FrozenFileSpan::new(self.codemap, x.span));
        let parameter_name = self.parameter_name(x.ident);
        Ok(IrSpanned {
            span,
            node: match &x.node.kind {
                DefParamKind::Regular(_mode, default_value) => ParameterCompiled::Normal(
                    parameter_name,
                    self.expr_for_type(x.ty).map(|t| t.node),
                    default_value.as_ref().map(|d| self.expr(d)).transpose()?,
                ),
                DefParamKind::Args => ParameterCompiled::Args(
                    parameter_name,
                    self.expr_for_type(x.ty).map(|t| t.node),
                ),
                DefParamKind::Kwargs => ParameterCompiled::KwArgs(
                    parameter_name,
                    self.expr_for_type(x.ty).map(|t| t.node),
                ),
            },
        })
    }

    pub fn function(
        &mut self,
        name: &str,
        signature_span: FrozenFileSpan,
        identifier_span: FrozenFileSpan,
        scope_id: ScopeId,
        params: &[CstParameter],
        return_type: Option<&CstTypeExpr>,
        suite: &CstStmt,
    ) -> Result<ExprCompiled, CompilerInternalError> {
        let file = self.codemap.file_span(suite.span);
        let function_name = format!("{}.{}", file.file.filename(), name);
        let name = self.eval.frozen_heap().alloc_str_intern(name);

        let DefParams { params, indices } = match DefParams::unpack(params, &self.codemap) {
            Ok(def_params) => def_params,
            Err(e) => return Err(CompilerInternalError::from_eval_exception(e)),
        };

        // The parameters run in the scope of the parent, so compile them with the outer
        // scope
        let params: Vec<_> = params
            .iter()
            .map(|x| self.parameter(x))
            .collect::<Result<_, CompilerInternalError>>()?;
        let params = ParametersCompiled { params, indices };
        let return_type = self.expr_for_type(return_type).map(|t| t.node);

        let ty = Ty::function(
            params.to_ty_params(),
            return_type.map_or(Ty::any(), |t| t.as_ty().clone()),
        );

        self.enter_scope(scope_id);

        let docstring = DocString::extract_raw_starlark_docstring(suite);
        let body = self.stmt(suite, false)?;
        let scope_id = self.exit_scope();
        let scope_names = self.scope_data.get_scope(scope_id);

        let has_types = return_type.is_some() || params.has_types();

        let inline_def_body = if has_types {
            // It is harder to inline if a function declares parameter types or return type.
            None
        } else {
            inline_def_body(&params, &body)
        };

        let param_count = params.count_param_variables();

        let used = self
            .eval
            .frozen_heap()
            .alloc_any_array_value(&scope_names.used);
        let info = self.eval.module_env.frozen_heap().alloc_any_value(DefInfo {
            name,
            signature_span,
            identifier_span,
            parameter_captures: self
                .eval
                .frozen_heap()
                .alloc_any_array_value(&params.parameter_captures()),
            ty,
            codemap: self.codemap,
            docstring,
            used,
            parent: self
                .eval
                .frozen_heap()
                .alloc_any_array_value(&scope_names.parent),
            stmt_compiled: body.as_bc(
                &self.compile_context(return_type.is_some()),
                used,
                param_count,
                self.eval.module_env.frozen_heap(),
            ),
            body_stmts: body,
            inline_def_body,
            stmt_compile_context: self.compile_context(return_type.is_some()),
            globals: self.globals,
            shared_parameters: std::sync::OnceLock::new(),
            instantiated: std::sync::atomic::AtomicBool::new(false),
        });
        // Modified (bazel-rs): kept with the module ([`ModuleDefInfos`]).
        self.eval.module_env.def_infos.0.borrow_mut().push(info);

        Ok(ExprCompiled::Def(DefCompiled {
            function_name,
            params,
            return_type,
            info,
        }))
    }
}

/// Starlark function internal representation and implementation of
/// [`StarlarkValue`].
#[derive(
    Derivative,
    NoSerialize,
    ProvidesStaticType,
    Trace,
    Allocative,
    starlark_derive::StarlarkPagable
)]
#[derivative(Debug)]
pub(crate) struct DefGen<V> {
    /// The parameters, **kwargs etc including defaults (which are evaluated
    /// afresh each time). Modified (bazel-rs, mem5): `None` for an instance
    /// after the first of a function without default values, which shares
    /// `DefInfo::shared_parameters` ([`Self::parameters`]); boxed (a closure
    /// made in a loop is mostly this struct).
    own_parameters: Option<Box<ParametersSpec<V>>>,
    /// Indices of parameters, which are captured in nested defs.
    /// This is a copy of `DefInfo.parameter_captures`.
    parameter_captures: FrozenAnyArray<LocalSlotId>,
    // The types of the parameters.
    // (Sparse indexed array, (0, argm T) implies parameter 0 named arg must have type T).
    parameter_types: Vec<(LocalSlotId, String, TypeCompiled<FrozenValue>)>,
    pub(crate) return_type: Option<TypeCompiled<FrozenValue>>, // The return type annotation for the function
    /// Data created during function compilation but before function instantiation.
    /// `DefInfo` can be shared by multiple `def` instances, for example,
    /// `lambda` functions can be instantiated multiple times.
    pub(crate) def_info: FrozenAnyValue<DefInfo>,
    /// Any variables captured from the outer scope (nested def/lambda).
    /// Values are either [`Value`] or [`FrozenValue`] pointing respectively to
    /// [`ValueCaptured`] or [`FrozenValueCaptured`].
    captured: Vec<V>,
    // Important to ignore these field as it probably references DefGen in a cycle
    #[derivative(Debug = "ignore")]
    /// A reference to the module where the function is defined after the module has been frozen.
    /// When the module is not frozen yet, this field contains `None`, and function's module
    /// can be accessed from evaluator's module.
    #[allocative(skip)]
    pub(crate) module: AtomicFrozenAnyValueOption<FrozenModuleData>,
    /// This field is only used in `FrozenDef`. It is populated in `post_freeze`.
    #[derivative(Debug = "ignore")]
    #[allocative(skip)]
    #[starlark_pagable(
        serialize_with = "serialize_optimized_on_freeze_stmt",
        deserialize_with = "deserialize_optimized_on_freeze_stmt"
    )]
    optimized_on_freeze_stmt: StmtCompiledCell,
}

fn serialize_optimized_on_freeze_stmt(
    cell: &StmtCompiledCell,
    ctx: &mut dyn crate::pagable::StarlarkSerializeContext,
) -> crate::Result<()> {
    // SAFETY: `StmtCompiledCell::set` is only called from `DefGen::post_freeze`,
    // which runs as part of the freeze pipeline before the frozen def is
    // exposed to any caller. Pagable serialization is downstream of freeze,
    // so the cell is stable here.
    let bc: &Bc = unsafe { &*cell.cell.get() };
    <Bc as crate::pagable::StarlarkSerialize>::starlark_serialize(bc, ctx)
}

fn deserialize_optimized_on_freeze_stmt(
    ctx: &mut dyn crate::pagable::StarlarkDeserializeContext<'_>,
) -> crate::Result<StmtCompiledCell> {
    Ok(StmtCompiledCell {
        cell: UnsafeCell::new(
            <Bc as crate::pagable::StarlarkDeserialize>::starlark_deserialize(ctx)?,
        ),
    })
}

/// Modified: Bazel 9.3 `StarlarkFunction.repr`
/// (net/starlark/java/eval/StarlarkFunction.java:222-231): `<function NAME from
/// MODULE>`, where the module's client data prints its label
/// (cmdline/BazelModuleContext.java:133-135), the name this file was parsed as.
impl<V> Display for DefGen<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "<function {} from {}>",
            self.def_info.name.as_str(),
            self.def_info.codemap.filename()
        )
    }
}

pub(crate) type Def<'v> = DefGen<Value<'v>>;
pub(crate) type FrozenDef = DefGen<FrozenValue>;

starlark_complex_values!(Def);

impl<'v> Def<'v> {
    /// `parameters`: `None` shares `stmt`'s `DefInfo::shared_parameters`
    /// (set: a later instance of a function without default values).
    pub(crate) fn new(
        parameters: Option<ParametersSpec<Value<'v>>>,
        parameter_types: Vec<(LocalSlotId, String, TypeCompiled<FrozenValue>)>,
        return_type: Option<TypeCompiled<FrozenValue>>,
        stmt: FrozenAnyValue<DefInfo>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let captured = stmt
            .parent
            .as_ref()
            .map(|copy| eval.clone_slot_capture(copy, &stmt));
        debug_assert!(parameters.is_some() || stmt.shared_parameters.get().is_some());
        Ok(eval.heap().alloc(Self {
            own_parameters: parameters.map(Box::new),
            parameter_captures: stmt.parameter_captures,
            parameter_types,
            return_type,
            captured,
            module: AtomicFrozenAnyValueOption::new(eval.top_frame_def_frozen_module(false)?),
            optimized_on_freeze_stmt: StmtCompiledCell::new(),
            def_info: stmt,
        }))
    }
}

impl<'v> Freeze for Def<'v> {
    type Frozen = FrozenDef;

    fn freeze(self, freezer: &Freezer) -> FreezeResult<Self::Frozen> {
        // A frozen `def` holds its own list (as before; frozen ones are few).
        let parameters = match self.own_parameters {
            Some(own) => own.freeze(freezer)?,
            None => self
                .def_info
                .shared_parameters
                .get()
                .expect("an instance without its own parameters shares its DefInfo's")
                .clone(),
        };
        let parameter_types = self.parameter_types.freeze(freezer)?;
        let return_type = self.return_type.freeze(freezer)?;
        let captured = self.captured.try_map(|x| x.freeze(freezer))?;
        let module = AtomicFrozenAnyValueOption::new(self.module.load_relaxed());
        Ok(FrozenDef {
            own_parameters: Some(parameters),
            parameter_captures: self.parameter_captures,
            parameter_types,
            return_type,
            def_info: self.def_info,
            captured,
            module,
            optimized_on_freeze_stmt: self.optimized_on_freeze_stmt,
        })
    }
}

pub(crate) trait DefLike<'v> {
    const FROZEN: bool;
}

impl<'v> DefLike<'v> for DefGen<Value<'v>> {
    const FROZEN: bool = false;
}

impl<'v> DefLike<'v> for DefGen<FrozenValue> {
    const FROZEN: bool = true;
}

#[starlark_value(type = FUNCTION_TYPE)]
impl<'v, V: ValueLike<'v>> StarlarkValue<'v> for DefGen<V>
where
    Self: ProvidesStaticType<'v> + DefLike<'v>,
{
    fn name_for_call_stack(&self, _me: Value<'v>) -> String {
        self.def_info.name.as_str().to_owned()
    }

    fn invoke(
        &self,
        me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> crate::Result<Value<'v>> {
        self.invoke_impl(me, &args.0, eval)
    }

    fn documentation(&self) -> DocItem {
        let mut parameter_types = vec![Ty::any(); self.parameters().len()];
        for (idx, _, ty) in &self.parameter_types {
            // Local slot number for parameter is the same as parameter index.
            parameter_types[idx.0 as usize] = ty.as_ty().clone();
        }

        let return_type = self.return_type.map_or(Ty::any(), |r| r.as_ty().clone());

        let function_docs = DocFunction::from_docstring(
            DocStringKind::Starlark,
            self.parameters()
                .documentation(parameter_types, HashMap::new()),
            return_type,
            self.def_info.docstring.as_ref().map(String::as_ref),
        );

        DocItem::Member(DocMember::Function(function_docs))
    }

    fn typechecker_ty(&self) -> Option<Ty> {
        Some(self.def_info.ty.clone())
    }

    fn write_hash(&self, hasher: &mut StarlarkHasher) -> crate::Result<()> {
        // It's hard to come up with a good hash here, but let's at least make an effort.
        self.def_info.name.write_hash(hasher)
    }
}

impl<'v, V: ValueLike<'v>> DefGen<V> {
    /// Modified (bazel-rs, mem5): the parameter list, this instance's own or
    /// the one its `DefInfo` shares.
    pub(crate) fn parameters(&self) -> &ParametersSpec<Value<'v>> {
        match &self.own_parameters {
            Some(own) => own.as_value(),
            None => self
                .def_info
                .shared_parameters
                .get()
                .expect("an instance without its own parameters shares its DefInfo's")
                .as_value(),
        }
    }
}

impl FrozenDef {
    /// Modified (bazel-rs, mem5): [`Self::parameters`] with its frozen
    /// default values.
    pub(crate) fn frozen_parameters(&self) -> &ParametersSpec<FrozenValue> {
        match &self.own_parameters {
            Some(own) => own,
            None => self
                .def_info
                .shared_parameters
                .get()
                .expect("an instance without its own parameters shares its DefInfo's"),
        }
    }
}

impl<'v, V: ValueLike<'v>> DefGen<V>
where
    Self: DefLike<'v>,
{
    pub(crate) fn bc(&self) -> &Bc {
        if Self::FROZEN {
            self.optimized_on_freeze_stmt.get()
        } else {
            &self.def_info.stmt_compiled
        }
    }

    fn check_parameter_types(&self, eval: &mut Evaluator<'v, '_, '_>) -> crate::Result<()> {
        let start = if eval.typecheck_profile.enabled {
            Some(ProfilerInstant::now())
        } else {
            None
        };
        for (i, arg_name, ty) in &self.parameter_types {
            match eval.current_frame.get_slot(i.to_captured_or_not()) {
                None => {
                    panic!("Not allowed optional unassigned with type annotations on them")
                }
                Some(v) => ty.check_type(v, Some(arg_name))?,
            }
        }
        if let Some(start) = start {
            eval.typecheck_profile
                .add(self.def_info.name, start.elapsed());
        }
        Ok(())
    }

    pub(crate) fn check_return_type(
        &self,
        ret: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> crate::Result<()> {
        let return_type_ty: TypeCompiled<FrozenValue> = self
            .return_type
            .ok_or_else(|| crate::Error::new_other(DefError::CheckReturnTypeNoType))?;
        let start = if eval.typecheck_profile.enabled {
            Some(ProfilerInstant::now())
        } else {
            None
        };
        return_type_ty.check_type(ret, None)?;
        if let Some(start) = start {
            eval.typecheck_profile
                .add(self.def_info.name, start.elapsed());
        }
        Ok(())
    }

    #[inline(always)]
    fn invoke_impl<'a, A: ArgumentsImpl<'v, 'a>>(
        &self,
        me: Value<'v>,
        args: &A,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> crate::Result<Value<'v>>
    where
        'v: 'a,
    {
        let bc = self.bc();
        alloca_frame(
            eval,
            bc.local_count,
            bc.max_stack_size,
            bc.max_loop_depth,
            |eval| {
                // SAFETY: `slots` is unique: `alloca_frame` just allocated the frame,
                //   so there are no references to the frame except `eval.current_frame`.
                //   We use `slots` only in `collect_inline`,
                //   which does not have access to `eval` thus cannot access the frame indirectly.
                let slots = unsafe { eval.current_frame.locals_mut() };
                self.parameters().collect_inline(args, slots, eval.heap())?;
                self.invoke_raw(me, eval)
            },
        )
    }

    pub(crate) fn invoke_with_args<'a, A: ArgumentsImpl<'v, 'a>>(
        &self,
        me: Value<'v>,
        args: &A,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> crate::Result<Value<'v>>
    where
        'v: 'a,
    {
        // This is trivial function which delegates to `invoke_impl`.
        // `invoke_impl` is called from two places,
        // giving this function different name makes this function easier to see in profiler.
        self.invoke_impl(me, args, eval)
    }

    /// Invoke the function, assuming that:
    /// * the frame has been allocated and stored in `eval.current_frame`
    /// * the arguments have been collected into the frame
    #[inline(always)]
    fn invoke_raw(
        &self,
        me: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> crate::Result<Value<'v>> {
        // println!("invoking {}", self.def.stmt.name.node);

        // Modified: Bazel rejects a call of a function whose code is already
        // on the call stack, after binding its arguments
        // (StarlarkFunction.java:571-574). The error is located at the
        // function itself, Bazel's innermost traceback frame. A function
        // whose body can be inlined calls nothing that can run Starlark code
        // (see `def_inline`), so it is never part of a recursive cycle and
        // need not be tracked.
        if self.def_info.inline_def_body.is_some() {
            return self.invoke_entered(me, eval);
        }
        if !eval.enter_def(self.def_info) {
            return Err(self.recursive_call_error());
        }
        let result = self.invoke_entered(me, eval);
        eval.exit_def();
        result
    }

    /// Modified: `invoke_raw` after the recursion check (`enter_def`).
    #[inline(always)]
    fn invoke_entered(
        &self,
        me: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> crate::Result<Value<'v>> {
        if !self.parameter_types.is_empty() {
            self.check_parameter_types(eval)?;
        }

        // Parameters are collected into local slots without captures
        // (to avoid even more branches in parameter capture),
        // and this loop wraps captured parameters.
        for &captured in self.parameter_captures.as_slice() {
            eval.wrap_local_slot_captured(captured);
        }

        // Copy over the parent slots.
        // Explicitly check `self.captured` is not empty to avoid accessing
        // self.def_info.scope_names which is two indirections.
        if !self.captured.is_empty() {
            for (copy, captured) in self.def_info.parent.iter().zip(self.captured.iter()) {
                eval.current_frame.set_slot(copy.child, captured.to_value());
            }
        }

        if Self::FROZEN {
            debug_assert!(self.module.load_relaxed().is_some());
        }

        eval.eval_bc(me, self.bc())
            .map_err(EvalException::into_error)
    }

    /// Modified: `function 'NAME' called recursively`, at the function's
    /// location (`def` identifier or `lambda` start).
    #[cold]
    #[inline(never)]
    fn recursive_call_error(&self) -> crate::Error {
        let mut error = crate::Error::new_kind(crate::ErrorKind::Function(
            DefError::CalledRecursively(self.def_info.name.as_str().to_owned()).into(),
        ));
        let span = self.def_info.identifier_span;
        error.set_span(span.span(), span.file().as_ref());
        error
    }

    pub(crate) fn resolve_arg_name(&self, name: Hashed<&str>) -> ResolvedArgName {
        self.parameters().resolve_name(name)
    }

    pub(crate) fn dump_debug(&self) -> String {
        let mut w = String::new();
        writeln!(w, "Bytecode:").unwrap();
        self.bc()
            .dump_debug()
            .lines()
            .for_each(|l| writeln!(w, "  {l}").unwrap());
        w
    }
}

impl FrozenDef {
    pub(crate) fn post_freeze(
        &self,
        module: FrozenAnyValue<FrozenModuleData>,
        heap: Heap<'_>,
        frozen_heap: &FrozenHeap,
    ) {
        // Module passed to this function is not always module where the function is declared:
        // A function can be created in a frozen module and frozen later in another module.
        // `def_module` variable contains a module where this `def` is declared.
        let def_module = match self.module.load_relaxed() {
            None => {
                self.module.store_relaxed(module);
                module
            }
            Some(module) => module,
        };

        // Now perform the optimization of function body with fully frozen module:
        // all module variables are frozen, so we can inline more aggressively.
        let body_optimized = self
            .def_info
            .body_stmts
            .optimize(&mut OptCtx::new(
                &mut OptimizeOnFreezeContext {
                    module: &def_module,
                    heap,
                    frozen_heap,
                },
                self.parameters().len().try_into().unwrap(),
            ))
            .as_bc(
                &self.def_info.stmt_compile_context,
                self.def_info.used,
                self.parameters().len() as u32,
                frozen_heap,
            );

        // Store the optimized body.
        // This is (relatively) safe because we know that during freeze
        // nobody has a reference to stmt: nobody is executing this `def`.
        unsafe {
            self.optimized_on_freeze_stmt.set(body_optimized);
        }
    }
}

register_starlark_any!(DefInfo);
register_starlark_any!(CopySlotFromParent);

// ---- Modified (bazel-rs): portable `def` and `lambda` values ----------------

/// Modified (bazel-rs): the `DefInfo` of every `def` and `lambda` a module
/// compiled, in compilation order (crate::environment::Module). A frozen
/// function's code is found again by its name and location in another
/// evaluation of the same file ([`PortableDef::instantiate`]).
#[derive(Default)]
pub(crate) struct ModuleDefInfos(pub(crate) std::cell::RefCell<Vec<FrozenAnyValue<DefInfo>>>);

impl fmt::Debug for ModuleDefInfos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ModuleDefInfos({})", self.0.borrow().len())
    }
}

impl ModuleDefInfos {
    pub(crate) fn freeze(self) -> FrozenDefInfos {
        FrozenDefInfos(self.0.into_inner())
    }
}

/// Modified (bazel-rs): [`ModuleDefInfos`] of a frozen module.
#[derive(Default, Allocative)]
pub(crate) struct FrozenDefInfos(#[allocative(skip)] pub(crate) Vec<FrozenAnyValue<DefInfo>>);

impl fmt::Debug for FrozenDefInfos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FrozenDefInfos({})", self.0.len())
    }
}

/// Modified (bazel-rs): the kind of one parameter of a [`PortableDef`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortableParamKind<V> {
    /// A parameter without default.
    Required,
    /// A parameter of a native function without default (never a `def`'s).
    Optional,
    /// A parameter with its default value (evaluated when the `def` ran).
    Defaulted(V),
    /// `*args`.
    Args,
    /// `**kwargs`.
    Kwargs,
}

/// Modified (bazel-rs): a frozen `def` or `lambda` value taken apart: its
/// code (found again by its name, file and identifier span in another
/// evaluation of the same file) and what the `def` statement evaluated when
/// it ran — the parameter defaults and the captured variables of a nested
/// function. Instantiated against a module evaluated from the same source,
/// it is the same function: the same compiled code and module globals,
/// equal defaults and captured values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortableDef<V> {
    /// The function's name (`lambda` for a lambda).
    pub name: String,
    /// The file (code map name) the function is written in.
    pub file: String,
    /// The identifier span (`def` name, or the start of the `lambda`): byte
    /// offsets in the file.
    pub begin: u32,
    /// The end of the identifier span.
    pub end: u32,
    /// The name in argument-binding errors.
    pub function_name: String,
    /// The parameters in order (`*args` and `**kwargs` named as the
    /// parameter list names them).
    pub params: Vec<(String, PortableParamKind<V>)>,
    /// Parameters that can only be filled positionally (DefParamIndices).
    pub num_positional_only: u32,
    /// Parameters that can be filled positionally.
    pub num_positional: u32,
    /// The index of `*args`, if any.
    pub args: Option<u32>,
    /// The index of `**kwargs`, if any.
    pub kwargs: Option<u32>,
    /// The captured variables of a nested function, in the order its code
    /// copies them from the enclosing frame (`None`: not assigned yet).
    pub captured: Vec<Option<V>>,
}

impl PortableDef<FrozenValue> {
    /// Take the frozen `def` or `lambda` `value` apart; an error for any
    /// other value and for a function with type annotations.
    pub fn of(value: FrozenValue) -> Result<PortableDef<FrozenValue>, String> {
        let def = value
            .to_value()
            .downcast_ref::<FrozenDef>()
            .ok_or_else(|| format!("{} is not a def or lambda", value.to_value().get_type()))?;
        if !def.parameter_types.is_empty() || def.return_type.is_some() {
            return Err(format!(
                "function {} has type annotations",
                def.def_info.name.as_str()
            ));
        }
        let (function_name, params, indices, def_style) = def.frozen_parameters().portable_parts();
        if !def_style {
            return Err(format!(
                "function {} has a native parameter list",
                def.def_info.name.as_str()
            ));
        }
        let params = params
            .into_iter()
            .map(|(name, kind)| {
                use crate::eval::runtime::params::spec::ParameterKind;
                let kind = match kind {
                    ParameterKind::Required => PortableParamKind::Required,
                    ParameterKind::Optional => PortableParamKind::Optional,
                    ParameterKind::Defaulted(value) => PortableParamKind::Defaulted(value),
                    ParameterKind::Args => PortableParamKind::Args,
                    ParameterKind::KWargs => PortableParamKind::Kwargs,
                };
                (name, kind)
            })
            .collect();
        let mut captured = Vec::with_capacity(def.captured.len());
        for cell in &def.captured {
            let value = crate::values::layout::value_captured::value_captured_get(cell.to_value());
            captured.push(match value {
                None => None,
                Some(value) => Some(value.unpack_frozen().ok_or_else(|| {
                    format!(
                        "function {} captured an unfrozen value",
                        def.def_info.name.as_str()
                    )
                })?),
            });
        }
        let info = def.def_info;
        let span = info.identifier_span.span();
        Ok(PortableDef {
            name: info.name.as_str().to_owned(),
            file: info.codemap.filename().to_owned(),
            begin: span.begin().get(),
            end: span.end().get(),
            function_name,
            params,
            num_positional_only: indices.num_positional_only,
            num_positional: indices.num_positional,
            args: indices.args,
            kwargs: indices.kwargs,
            captured,
        })
    }
}

impl<'v> PortableDef<Value<'v>> {
    /// The function this describes, allocated on `module`'s heap (it is
    /// frozen with `module`): the code the `defining` module compiled at
    /// this name, file and span, with these defaults and captured values,
    /// its globals those of `defining`. An error when `defining` compiled
    /// no such function or the description does not fit its code.
    pub fn instantiate(
        &self,
        defining: &crate::environment::FrozenModule,
        module: &crate::environment::Module<'v>,
    ) -> Result<Value<'v>, String> {
        let data = defining.data();
        let info = data
            .def_infos
            .0
            .iter()
            .copied()
            .find(|info| {
                let span = info.identifier_span.span();
                info.name.as_str() == self.name
                    && span.begin().get() == self.begin
                    && span.end().get() == self.end
                    && info.codemap.filename() == self.file
            })
            .ok_or_else(|| {
                format!(
                    "{} compiled no function {} at {}..{}",
                    self.file, self.name, self.begin, self.end
                )
            })?;
        if info.parent.len() != self.captured.len() {
            return Err(format!(
                "function {} captures {} variables, not {}",
                self.name,
                info.parent.len(),
                self.captured.len()
            ));
        }
        use crate::eval::runtime::params::spec::ParameterKind;
        let mut params = Vec::with_capacity(self.params.len());
        for (index, (name, kind)) in self.params.iter().enumerate() {
            let kind = match kind {
                PortableParamKind::Required => ParameterKind::Required,
                PortableParamKind::Optional => ParameterKind::Optional,
                PortableParamKind::Defaulted(value) => ParameterKind::Defaulted(*value),
                PortableParamKind::Args => ParameterKind::Args,
                PortableParamKind::Kwargs => ParameterKind::KWargs,
            };
            // A parameter's slot is its index, named as the code names it.
            if !matches!(kind, ParameterKind::Args | ParameterKind::KWargs)
                && info.used.get(index).map(|used| used.as_str()) != Some(name.as_str())
            {
                return Err(format!(
                    "function {} has no parameter {name} at {index}",
                    self.name
                ));
            }
            params.push((name.clone(), kind));
        }
        let parameters = ParametersSpec::from_portable_parts(
            self.function_name.clone(),
            params,
            DefParamIndices {
                num_positional: self.num_positional,
                num_positional_only: self.num_positional_only,
                args: self.args,
                kwargs: self.kwargs,
            },
            true,
        )?;
        if parameters.len() > info.used.len() {
            return Err(format!("function {} has more parameters", self.name));
        }
        module.frozen_heap().add_reference(defining.frozen_heap());
        // Modified (bazel-rs): the heap references what it reaches
        // (Heap::owned_frozen_value).
        module.heap().add_reference(defining.frozen_heap());
        let heap = module.heap();
        let captured = self
            .captured
            .iter()
            .map(|value| {
                heap.alloc_complex(crate::values::layout::value_captured::ValueCaptured::new(
                    *value,
                ))
            })
            .collect();
        Ok(heap.alloc(Def {
            own_parameters: Some(Box::new(parameters)),
            parameter_captures: info.parameter_captures,
            parameter_types: Vec::new(),
            return_type: None,
            captured,
            module: AtomicFrozenAnyValueOption::new(Some(data)),
            optimized_on_freeze_stmt: StmtCompiledCell::new(),
            def_info: info,
        }))
    }
}

/// Modified (bazel-rs): whether the frozen functions `a` and `b` run the
/// same compiled code against the same module (parameters and captured
/// values aside: compare their [`PortableDef`]s).
pub fn def_same_code(a: FrozenValue, b: FrozenValue) -> bool {
    match (
        a.to_value().downcast_ref::<FrozenDef>(),
        b.to_value().downcast_ref::<FrozenDef>(),
    ) {
        (Some(a), Some(b)) => {
            let module = |def: &FrozenDef| def.module.load_relaxed().map(|m| m.to_frozen_value());
            a.def_info
                .to_frozen_value()
                .to_value()
                .ptr_eq(b.def_info.to_frozen_value().to_value())
                && match (module(a), module(b)) {
                    (Some(x), Some(y)) => x.to_value().ptr_eq(y.to_value()),
                    _ => false,
                }
        }
        _ => false,
    }
}

/// Modified (bazel-rs): whether the frozen function `value`'s globals are
/// those of `module` (the module whose evaluation created it).
pub fn def_module_is(value: FrozenValue, module: &crate::environment::FrozenModule) -> bool {
    value
        .to_value()
        .downcast_ref::<FrozenDef>()
        .and_then(|def| def.module.load_relaxed())
        .is_some_and(|data| {
            data.to_frozen_value()
                .to_value()
                .ptr_eq(module.data().to_frozen_value().to_value())
        })
}

/// Modified (bazel-rs): what Bazel's `starlark_doc_extract` reads of a `def`
/// or `lambda` (StarlarkFunction.getDocumentation, getLocation, getModule):
/// see [`def_documentation`].
#[derive(Debug, Clone)]
pub struct DefDocumentation<'v> {
    /// The function's name (`lambda` for a lambda).
    pub name: String,
    /// The raw (untrimmed) docstring literal, if the body starts with one.
    pub docstring: Option<String>,
    /// The function's location: the `def` identifier, or the start of a
    /// `lambda` expression.
    pub location: FileSpan,
    /// The globals of the module the function was defined in (private ones
    /// included), in slot order; empty when that module is not frozen yet.
    pub module_globals: Vec<(String, Value<'v>)>,
    /// The parameter names as written (`*args`/`**kwargs` without stars;
    /// the parameter list names them generically), in parameter order.
    pub parameter_names: Vec<String>,
}

/// Modified (bazel-rs, mem5): the parameter lists of the `def` or `lambda`
/// `value`: whether it holds its own (`false`: an instance after the first of
/// a function without default values, sharing its function's), and whether
/// its function's shared list was built; `None` for any other value.
#[doc(hidden)]
pub fn def_parameter_lists(value: Value) -> Option<(bool, bool)> {
    let (own, info) = match value.downcast_ref::<Def>() {
        Some(def) => (def.own_parameters.is_some(), def.def_info),
        None => {
            let def = value.downcast_ref::<FrozenDef>()?;
            (def.own_parameters.is_some(), def.def_info)
        }
    };
    Some((own, info.shared_parameters.get().is_some()))
}

/// Modified (bazel-rs): the [`DefDocumentation`] of a `def` or `lambda`
/// value; `None` for any other value.
pub fn def_documentation<'v>(value: Value<'v>) -> Option<DefDocumentation<'v>> {
    let (info, module, count) = if let Some(def) = value.downcast_ref::<FrozenDef>() {
        (def.def_info, def.module.load_relaxed(), def.parameters().len())
    } else if let Some(def) = value.downcast_ref::<Def>() {
        (def.def_info, def.module.load_relaxed(), def.parameters().len())
    } else {
        return None;
    };
    // A parameter's local slot is its index (see PortableDef::instantiate).
    let parameter_names = (0..count)
        .filter_map(|index| info.used.get(index).map(|name| name.as_str().to_owned()))
        .collect();
    let mut module_globals = Vec::new();
    if let Some(module) = module {
        let mut slots: Vec<_> = module.names.all_symbols().collect();
        slots.sort_by_key(|(_, slot)| slot.0);
        for (name, slot) in slots {
            if let Some(global) = module.get_slot(slot) {
                module_globals.push((name.as_str().to_owned(), global.to_value()));
            }
        }
    }
    Some(DefDocumentation {
        name: info.name.as_str().to_owned(),
        docstring: info.docstring.clone(),
        location: info.identifier_span.to_file_span(),
        module_globals,
        parameter_names,
    })
}
