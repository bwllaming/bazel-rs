//! Closures share their parameter list (docs/MEMORY.md "A module extension's
//! closures (mem5)", docs/STARLARK_VENDOR.md "Shared parameter lists of
//! closures"): every instance of a `def`/`lambda` without default values binds
//! its arguments with one list, built at its first instance. Binding, error
//! texts and frozen closures stay what each instance's own list gave, and a
//! closure made in a loop takes a fraction of the heap it took.

use starlark::environment::{FrozenModule, Globals, Module};
use starlark::eval::Evaluator;
use starlark::syntax::{AstModule, Dialect};

const FACTORIES: &str = r#"
def member_of(r):
    return lambda t: t in r

def mkmethod(self, method):
    return lambda *args, **kwargs: method(self, *args, **kwargs)

def named(a, *, b):
    def f(x, /, y, *rest, z, **kw):
        return (a, b, x, y, rest, z, kw)
    return f

def defaulted(d):
    return lambda t, u = d: (t, u)

def loop(n):
    for i in range(n):
        member_of(i)
"#;

fn eval(module: &Module, source: &str) -> Result<(), String> {
    let dialect = Dialect {
        enable_keyword_only_arguments: true,
        enable_positional_only_arguments: true,
        ..Dialect::Extended
    };
    let ast =
        AstModule::parse("closures.bzl", source.to_owned(), &dialect).map_err(|e| e.to_string())?;
    Evaluator::new(module)
        .eval_module(ast, &Globals::standard())
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn frozen(source: &str) -> FrozenModule {
    Module::with_temp_heap(|module| {
        eval(&module, source).unwrap_or_else(|e| panic!("{source}\n{e}"));
        module.freeze().unwrap()
    })
}

/// The message of calling `callee` with `args` (a Starlark argument list).
fn call_error(module: &Module, callee: &str, args: &str) -> String {
    let error = eval(module, &format!("{callee}({args})")).expect_err(callee);
    // Only the message: the traceback's locations differ between the callers.
    error
        .lines()
        .find(|line| line.starts_with("error:"))
        .unwrap_or_else(|| panic!("{error}"))
        .to_owned()
}

#[test]
fn instances_without_defaults_bind_as_their_own_list_would() {
    Module::with_temp_heap(|module| {
        eval(
            &module,
            &format!(
                "{FACTORIES}
fs = [member_of([i]) for i in range(100)]
all([f(i) for i, f in enumerate(fs)]) or fail('in')
not fs[7](8) or fail('not in')
m = mkmethod('self', lambda s, *a, **k: (s, a, k))
m(1, 2, k = 3) == ('self', (1, 2), {{'k': 3}}) or fail(str(m(1, 2, k = 3)))
mkmethod('o', lambda s: s)() == 'o' or fail('no args')
g = named(1, b = 2)
g(10, 20, 30, z = 40, w = 50) == (1, 2, 10, 20, (30,), 40, {{'w': 50}}) or fail('named')
g(10, y = 20, z = 1) == (1, 2, 10, 20, (), 1, {{}}) or fail('keyword y')
d1 = defaulted(1)
d2 = defaulted(2)
(d1(0), d2(0), d1(0, u = 5), d2(t = 3)) == ((0, 1), (0, 2), (0, 5), (3, 2)) or fail('defaults')
"
            ),
        )
        .unwrap();
    });
}

#[test]
fn binding_errors_are_the_same_for_every_instance_and_when_frozen() {
    let factories = frozen(&format!(
        "{FACTORIES}
kept = member_of([0])
kept_named = named(1, b = 2)
kept_method = mkmethod('o', lambda s: s)
"
    ));
    // (factory, arguments, Bazel's StarlarkFunction binding text)
    let cases = [
        (
            "member_of([0])",
            "",
            "lambda() missing 1 required positional argument: t",
        ),
        (
            "member_of([0])",
            "1, 2",
            "lambda() accepts no more than 1 positional argument but got 2",
        ),
        (
            "member_of([0])",
            "u = 1",
            "lambda() got unexpected keyword argument: u",
        ),
        (
            "named(1, b = 2)",
            "x = 1, y = 2, z = 3",
            "f() missing 1 required positional argument: x",
        ),
        (
            "named(1, b = 2)",
            "1, 2",
            "f() missing 1 required keyword-only argument: z",
        ),
        (
            "mkmethod('o', lambda s: s)",
            "1",
            "lambda() accepts no more than 1 positional argument but got 2",
        ),
    ];
    for (factory, args, message) in cases {
        let kept = match factory {
            "member_of([0])" => "kept",
            "named(1, b = 2)" => "kept_named",
            _ => "kept_method",
        };
        Module::with_temp_heap(|module| {
            for name in [
                "member_of",
                "named",
                "mkmethod",
                "kept",
                "kept_named",
                "kept_method",
            ] {
                let value = factories.get(name).unwrap();
                module.set(name, module.heap().access_owned_frozen_value(&value));
            }
            // The first instance builds the shared list, a later one uses it.
            eval(&module, &format!("first = {factory}")).unwrap();
            eval(&module, "[member_of(i) for i in range(10)]").unwrap();
            eval(&module, &format!("later = {factory}")).unwrap();
            let first = call_error(&module, "first", args);
            let later = call_error(&module, "later", args);
            let frozen = call_error(&module, kept, args);
            assert_eq!(first, format!("error: {message}"), "{factory}({args})");
            assert_eq!(first, later, "{factory}({args})");
            assert_eq!(first, frozen, "{factory}({args})");
        });
    }
}

#[test]
fn closures_made_on_many_threads_share_one_list() {
    let factories = frozen(FACTORIES);
    std::thread::scope(|scope| {
        for thread in 0..4i32 {
            let factories = &factories;
            scope.spawn(move || {
                Module::with_temp_heap(|module| {
                    let mut eval = Evaluator::new(&module);
                    let heap = module.heap();
                    let factory =
                        heap.access_owned_frozen_value(&factories.get("member_of").unwrap());
                    for i in 0..200i32 {
                        let element = thread * 1000 + i;
                        let list = heap.alloc(vec![heap.alloc(element)]);
                        let closure = eval.eval_function(factory, &[list], &[]).unwrap();
                        for (probe, expected) in [(element, true), (element + 1, false)] {
                            let hit = eval
                                .eval_function(closure, &[heap.alloc(probe)], &[])
                                .unwrap();
                            assert_eq!(hit.unpack_bool(), Some(expected));
                        }
                    }
                });
            });
        }
    });
}

/// The heap a closure made in a loop takes (its instance and captured cell;
/// it was ~320 bytes with its own list inline and the list's allocations
/// besides).
#[test]
fn a_closure_takes_less_heap_than_its_own_parameter_list_did() {
    let factories = frozen(FACTORIES);
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        let heap = module.heap();
        let used = || heap.allocated_bytes() - heap.available_bytes();
        let before = used();
        let count = 20_000;
        let lp = heap.access_owned_frozen_value(&factories.get("loop").unwrap());
        eval.eval_function(lp, &[heap.alloc(count)], &[]).unwrap();
        let each = (used() - before) / count as usize;
        assert!(each < 260, "{each} bytes per closure");
    });
}
