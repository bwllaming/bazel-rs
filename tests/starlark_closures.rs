//! Closures share their parameter list (docs/MEMORY.md "A module extension's
//! closures (mem5)", docs/STARLARK_VENDOR.md "Shared parameter lists of
//! closures"): the first instance of a `def`/`lambda` without default values
//! builds its own list, as every instance did before; the later ones bind with
//! one list, built at the second. Binding, error texts and frozen closures
//! stay what each instance's own list gave, a top-level `def` keeps one list,
//! and a closure made in a loop takes a fraction of the memory it took.

use starlark::environment::{FrozenModule, Globals, Module};
use starlark::eval::{Evaluator, def_parameter_lists};
use starlark::syntax::{AstModule, Dialect};

// The unsafe allowance is the allocator shim std::alloc's API requires.
#[allow(unsafe_code)]
mod allocations {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    /// The bytes of small allocations (below 512 bytes: a parameter list's,
    /// a closure's captured values; the heap's chunks start at 512) this
    /// thread made and did not free (counted per thread: the tests run in
    /// parallel).
    struct ThreadCounting;

    thread_local! {
        static LIVE: Cell<isize> = const { Cell::new(0) };
    }

    fn count(size: usize, delta: isize) {
        if size < 512 {
            let _ = LIVE.try_with(|live| live.set(live.get() + delta));
        }
    }

    // SAFETY: every call is forwarded to `System`; the counter only adds.
    unsafe impl GlobalAlloc for ThreadCounting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let pointer = unsafe { System.alloc(layout) };
            if !pointer.is_null() {
                count(layout.size(), layout.size() as isize);
            }
            pointer
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let pointer = unsafe { System.alloc_zeroed(layout) };
            if !pointer.is_null() {
                count(layout.size(), layout.size() as isize);
            }
            pointer
        }

        unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            let moved = unsafe { System.realloc(pointer, layout, size) };
            if !moved.is_null() {
                count(layout.size(), -(layout.size() as isize));
                count(size, size as isize);
            }
            moved
        }

        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            unsafe { System.dealloc(pointer, layout) };
            count(layout.size(), -(layout.size() as isize));
        }
    }

    #[global_allocator]
    static ALLOCATOR: ThreadCounting = ThreadCounting;

    /// The bytes of small allocations this thread holds.
    pub fn live() -> isize {
        LIVE.with(Cell::get)
    }
}

use allocations::live;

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

def top(t):
    return t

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

/// Make `names` of `from` globals of `module`.
fn import(module: &Module, from: &FrozenModule, names: &[&str]) {
    for name in names {
        let value = from.get(name).unwrap();
        module.set(name, module.heap().access_owned_frozen_value(&value));
    }
}

/// The parameter lists of global `name` of `module`: whether it holds its own
/// and whether its function's shared list was built.
fn lists(module: &Module, name: &str) -> (bool, bool) {
    def_parameter_lists(module.get(name).unwrap()).unwrap()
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

const NAMES: [&str; 6] = ["member_of", "mkmethod", "named", "defaulted", "top", "loop"];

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
fn binding_errors_are_the_same_for_the_first_a_later_and_a_frozen_instance() {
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
        // Compiled afresh: no instance of its closures exists yet.
        let factories = frozen(FACTORIES);
        Module::with_temp_heap(|module| {
            import(&module, &factories, &NAMES);
            eval(&module, &format!("first = {factory}")).unwrap();
            // Its own list, as every instance had; nothing shared yet.
            assert_eq!(lists(&module, "first"), (true, false), "{factory}: first");
            eval(&module, &format!("[{factory} for _ in range(3)]")).unwrap();
            eval(&module, &format!("later = {factory}")).unwrap();
            assert_eq!(lists(&module, "later"), (false, true), "{factory}: later");
            assert_eq!(lists(&module, "first"), (true, true), "{factory}: first");
            let first = call_error(&module, "first", args);
            let later = call_error(&module, "later", args);
            assert_eq!(first, format!("error: {message}"), "{factory}({args})");
            assert_eq!(first, later, "{factory}({args})");
        });
        // Frozen after the first: a later instance frozen with its own copy.
        let kept = Module::with_temp_heap(|module| {
            import(&module, &factories, &NAMES);
            eval(&module, &format!("kept = {factory}")).unwrap();
            assert_eq!(lists(&module, "kept"), (false, true), "{factory}: kept");
            module.freeze().unwrap()
        });
        Module::with_temp_heap(|module| {
            import(&module, &kept, &["kept"]);
            assert_eq!(
                lists(&module, "kept"),
                (true, true),
                "{factory}: frozen kept"
            );
            let frozen = call_error(&module, "kept", args);
            assert_eq!(frozen, format!("error: {message}"), "{factory}({args})");
        });
    }
    // A top-level `def` is its function's only instance: its own list, as
    // before, and no shared one.
    let factories = frozen(FACTORIES);
    Module::with_temp_heap(|module| {
        import(&module, &factories, &NAMES);
        for name in NAMES {
            assert_eq!(lists(&module, name), (true, false), "{name}");
        }
        assert_eq!(
            call_error(&module, "top", ""),
            "error: top() missing 1 required positional argument: t"
        );
    });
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

/// The memory a closure made in a loop takes: its instance and captured cell
/// on the heap (~304 bytes with its own list inline before) and almost nothing
/// besides (its own list's small allocations were ~250 bytes more).
#[test]
fn a_later_closure_takes_little_heap_and_no_list_of_its_own() {
    let factories = frozen(FACTORIES);
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        let heap = module.heap();
        let lp = heap.access_owned_frozen_value(&factories.get("loop").unwrap());
        let count = 20_000;
        let used = || heap.allocated_bytes() - heap.available_bytes();
        let (heap_before, live_before) = (used(), live());
        eval.eval_function(lp, &[heap.alloc(count)], &[]).unwrap();
        let on_heap = (used() - heap_before) / count as usize;
        let outside = (live() - live_before) / count as isize;
        assert!(on_heap < 260, "{on_heap} heap bytes per closure");
        assert!(outside < 64, "{outside} bytes per closure outside the heap");
    });
}

/// A top-level `def` without default values keeps one parameter list, as one
/// with a default value does: their small allocations are the same (a second,
/// shared list would add ~470 bytes per `def`).
#[test]
fn a_top_level_def_keeps_one_parameter_list() {
    let defs = |default: &str| -> String {
        (0..200)
            .map(|i| format!("def f{i}(alpha, beta, gamma{default}):\n    return alpha\n"))
            .collect()
    };
    let held = |source: String| -> isize {
        let before = live();
        let module = frozen(&source);
        let held = live() - before;
        drop(module);
        held
    };
    // Warm (interned names, thread-local caches) before measuring.
    held(defs(""));
    let without = held(defs(""));
    let with = held(defs(" = None"));
    let extra = (without - with) / 200;
    assert!(
        extra < 64,
        "a def without default values holds {extra} bytes more than one with a default \
         ({without} against {with} bytes for 200)"
    );
}
