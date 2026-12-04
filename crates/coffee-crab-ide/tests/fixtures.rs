//! IDE features on small multi-file projects.
//!
//! A fixture lists files (`//- path`, relative to `src/main/java`). `$0` marks the
//! cursor; `$1`, `$2`, ... mark expected positions. The markers are removed from the text.

use coffee_crab_analysis::Db;
use coffee_crab_ide::diagnostics::{self, Severity};
use coffee_crab_ide::{hover, nav, search, symbols};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct Fixture {
    root: PathBuf,
    db: Db,
    cursor: Option<(PathBuf, u32)>,
    marks: Vec<(u32, PathBuf, u32)>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(coffee_crab_project::cache_dir(&self.root));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn fixture(spec: &str) -> Fixture {
    let root = std::env::temp_dir().join(format!("coffee-crab-fixture-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(&root).unwrap();
    let src = root.join("src/main/java");
    let mut cursor = None;
    let mut marks = Vec::new();
    let mut files: Vec<(PathBuf, String)> = Vec::new();
    for line in spec.lines() {
        if let Some(p) = line.trim_start().strip_prefix("//- ") {
            files.push((src.join(p.trim()), String::new()));
        } else if let Some((_, text)) = files.last_mut() {
            text.push_str(line);
            text.push('\n');
        }
    }
    for (path, text) in &mut files {
        let mut out = String::new();
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '$' && chars.peek().is_some_and(|d| d.is_ascii_digit()) {
                let d = chars.next().unwrap().to_digit(10).unwrap();
                if d == 0 {
                    cursor = Some((path.clone(), out.len() as u32));
                } else {
                    marks.push((d, path.clone(), out.len() as u32));
                }
            } else {
                out.push(c);
            }
        }
        *text = out;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&*path, &*text).unwrap();
    }
    // a real model, so resolution diagnostics are on
    let mut model = coffee_crab_project::fallback_model(&root);
    model.fallback = false;
    let db = coffee_crab_ide::workspace::open_db(model, &Default::default());
    Fixture { root, db, cursor, marks }
}

impl Fixture {
    fn cursor(&self) -> (&Path, u32) {
        let (p, o) = self.cursor.as_ref().expect("fixture has no $0");
        (p, *o)
    }

    fn mark(&self, n: u32) -> (PathBuf, u32) {
        self.marks.iter().find(|m| m.0 == n).map(|m| (m.1.clone(), m.2)).unwrap_or_else(|| panic!("no mark ${n}"))
    }

    fn all_marks(&self) -> BTreeSet<(PathBuf, u32)> {
        self.marks.iter().map(|m| (m.1.clone(), m.2)).collect()
    }

    fn rel(&self, p: &Path) -> String {
        p.strip_prefix(self.root.join("src/main/java")).unwrap_or(p).display().to_string()
    }

    fn symbol(&self) -> coffee_crab_analysis::symbol::Symbol {
        let (p, o) = self.cursor();
        nav::symbol_at(&self.db, p, o).map(|s| s.0).expect("no symbol at the cursor")
    }

    /// Asserts that the declaration of the symbol at `$0` has its name at `$1`.
    fn check_def(&self) {
        let loc = nav::declaration(&self.db, &self.symbol()).expect("no declaration");
        let (p, o) = self.mark(1);
        assert_eq!((self.rel(&loc.path), loc.name.start), (self.rel(&p), o), "declaration");
    }

    fn refs(&self, include_decl: bool) -> BTreeSet<(PathBuf, u32)> {
        let sites = search::references(&self.db, &self.symbol(), include_decl, &AtomicBool::new(false)).ok().unwrap();
        sites.into_iter().map(|s| (s.path, s.range.start)).collect()
    }

    fn hover(&self) -> String {
        let (p, o) = self.cursor();
        hover::hover(&self.db, p, o).expect("no hover").markdown
    }
}

fn def(spec: &str) {
    fixture(spec).check_def();
}

// ------------------------------------------------------------------------- definition

#[test]
fn definition_of_locals_fields_and_params() {
    def("
//- p/A.java
package p;
class A {
  int $1count;
  void run(int n) {
    int x = n;
    $0count += x;
  }
}");
    def("
//- p/A.java
package p;
class A {
  void run(int $1n) {
    int x = $0n;
  }
}");
    def("
//- p/A.java
package p;
class A {
  void run() {
    for (String $1s : java.util.List.of(\"a\")) { System.out.println($0s); }
  }
}");
}

#[test]
fn definition_picks_the_overload() {
    def("
//- p/A.java
package p;
class A {
  void f(int i) {}
  void $1f(String s) {}
  void g() { $0f(\"x\"); }
}");
    def("
//- p/A.java
package p;
class A {
  void $1f(long i) {}
  void f(Object o) {}
  void g() { $0f(1); }
}");
}

#[test]
fn definition_across_files_and_inheritance() {
    def("
//- p/Base.java
package p;
public abstract class Base {
  protected String $1name() { return \"\"; }
}
//- q/Impl.java
package q;
import p.Base;
class Impl extends Base {
  void g() { System.out.println($0name()); }
}");
    def("
//- p/Shape.java
package p;
public interface Shape { double $1area(); }
//- p/Use.java
package p;
import java.util.List;
class Use {
  double total(List<? extends Shape> shapes) {
    return shapes.stream().mapToDouble(s -> s.$0area()).sum();
  }
}");
}

#[test]
fn definition_through_generic_inference() {
    def("
//- p/Item.java
package p;
public record Item(String $1label, int qty) {}
//- p/Use.java
package p;
import java.util.List;
import java.util.stream.Collectors;
class Use {
  List<String> labels(List<Item> items) {
    return items.stream().filter(i -> i.qty() > 0).map(i -> i.$0label()).collect(Collectors.toList());
  }
}");
    def("
//- p/Item.java
package p;
public class Item { public String $1label() { return \"\"; } }
//- p/Use.java
package p;
import java.util.*;
class Use {
  void g(Map<String, List<Item>> m) {
    m.computeIfAbsent(\"k\", k -> new ArrayList<>()).get(0).$0label();
  }
}");
}

#[test]
fn definition_of_method_references_and_constructors() {
    def("
//- p/A.java
package p;
import java.util.List;
class A {
  static int $1len(String s) { return s.length(); }
  void g(List<String> l) { l.stream().map(A::$0len).count(); }
}");
    def("
//- p/A.java
package p;
class A {
  A(int x) {}
  $1A(String s) {}
  static A make() { return new $0A(\"s\"); }
}");
}

#[test]
fn definition_of_nested_types_enums_and_static_imports() {
    def("
//- p/Outer.java
package p;
public class Outer {
  public enum Color { RED, $1GREEN }
}
//- q/Use.java
package q;
import static p.Outer.Color.GREEN;
class Use { Object c = $0GREEN; }");
    def("
//- p/Outer.java
package p;
public class Outer {
  public static class $1Inner {}
}
//- q/Use.java
package q;
import p.Outer;
class Use { Outer.$0Inner i; }");
    def("
//- p/Util.java
package p;
public class Util { public static int $1twice(int x) { return 2 * x; } }
//- q/Use.java
package q;
import static p.Util.*;
class Use { int y = $0twice(3); }");
}

#[test]
fn definition_of_pattern_bindings_and_switch() {
    def("
//- p/A.java
package p;
sealed interface S permits C, D {}
record C(int $1r) implements S {}
record D(int w) implements S {}
class A {
  int f(S s) {
    return switch (s) {
      case C c -> c.$0r();
      case D d -> d.w();
    };
  }
}");
    def("
//- p/A.java
package p;
class A {
  int f(Object o) {
    if (o instanceof String $1str && !str.isEmpty()) {
      return $0str.length();
    }
    return 0;
  }
}");
}

#[test]
fn definition_in_lambdas_and_anonymous_classes() {
    def("
//- p/A.java
package p;
import java.util.function.BiFunction;
class A {
  BiFunction<String, Integer, String> f = ($1a, b) -> $0a.repeat(b);
}");
    def("
//- p/A.java
package p;
class A {
  private int $1secret;
  Runnable r = new Runnable() {
    public void run() { System.out.println($0secret); }
  };
}");
}

// ------------------------------------------------------------------------- references

#[test]
fn references_to_a_method_across_files() {
    let f = fixture("
//- p/Svc.java
package p;
public class Svc {
  public void $1$0ping() {}
  void self() { $2ping(); this.$3ping(); }
}
//- q/Client.java
package q;
import p.Svc;
class Client {
  void go(Svc s) { s.$4ping(); Runnable r = s::$5ping; }
  void ping() {}
  void other() { ping(); }
}");
    assert_eq!(f.refs(true), f.all_marks());
    let mut without_decl = f.all_marks();
    without_decl.remove(&f.mark(1));
    assert_eq!(f.refs(false), without_decl);
}

#[test]
fn references_to_a_constructor_and_a_field() {
    let f = fixture("
//- p/P.java
package p;
public class P {
  public $1$0P(int x) {}
  public P() { $2this(1); }
}
//- p/Q.java
package p;
class Q extends P {
  Q() { $3super(2); }
  P make() { return new $4P(3); }
  P other() { return new P(); }
}");
    assert_eq!(f.refs(true), f.all_marks());
    let f = fixture("
//- p/P.java
package p;
public class P {
  int $1$0size;
  P(int size) { this.$2size = size; }
  int get() { return $3size; }
}");
    assert_eq!(f.refs(true), f.all_marks());
}

// ------------------------------------------------------------------------- implementations and hierarchies

#[test]
fn implementations_of_interface_methods_and_types() {
    let f = fixture("
//- p/Animal.java
package p;
public interface Animal { String $0sound(); }
//- p/Dog.java
package p;
public class Dog implements Animal { public String $1sound() { return \"woof\"; } }
//- p/Puppy.java
package p;
public class Puppy extends Dog { @Override public String $2sound() { return \"yip\"; } }
//- p/Cat.java
package p;
public class Cat implements Animal { public String $3sound() { return \"meow\"; } }
");
    let got: BTreeSet<(PathBuf, u32)> = search::implementations(&f.db, &f.symbol()).into_iter().map(|d| (d.path, d.name.start)).collect();
    assert_eq!(got, f.all_marks());

    let f = fixture("
//- p/Animal.java
package p;
public interface $0Animal {}
//- p/Dog.java
package p;
public class $1Dog implements Animal {}
//- p/Puppy.java
package p;
public class $2Puppy extends Dog {}
//- p/Plant.java
package p;
public class Plant {}
");
    let got: BTreeSet<(PathBuf, u32)> = search::implementations(&f.db, &f.symbol()).into_iter().map(|d| (d.path, d.name.start)).collect();
    assert_eq!(got, f.all_marks());
}

#[test]
fn call_hierarchy() {
    let f = fixture("
//- p/A.java
package p;
class A {
  void $0target() { helper(); }
  void helper() {}
  void $1one() { target(); }
  void $2two() { target(); target(); }
  void three() { helper(); }
}");
    let coffee_crab_analysis::symbol::Symbol::Method(m) = f.symbol() else { panic!("not a method") };
    let incoming = search::incoming_calls(&f.db, m, &AtomicBool::new(false)).ok().unwrap();
    let callers: BTreeSet<(PathBuf, u32)> = incoming
        .iter()
        .map(|(s, _, _)| {
            let d = nav::declaration(&f.db, s).unwrap();
            (d.path, d.name.start)
        })
        .collect();
    assert_eq!(callers, f.all_marks());
    let two = incoming.iter().find(|(s, _, _)| nav::declaration(&f.db, s).unwrap().name.start == f.mark(2).1).unwrap();
    assert_eq!(two.2.len(), 2, "two call sites in two()");
    let outgoing = search::outgoing_calls(&f.db, m);
    assert_eq!(outgoing.len(), 1);
}

// ------------------------------------------------------------------------- hover

#[test]
fn hover_shows_signature_and_javadoc() {
    let f = fixture("
//- p/A.java
package p;
import java.util.List;
class A {
  /**
   * Joins the parts.
   *
   * @param parts the {@code parts} to join
   * @return the joined text
   */
  static <T extends CharSequence> String join(List<T> parts, String sep) { return \"\"; }
  void g() { $0join(List.of(\"a\"), \",\"); }
}");
    let h = f.hover();
    assert!(h.contains("static <T extends CharSequence> String join(List<T> parts, String sep)"), "{h}");
    assert!(h.contains("in `p.A`"), "{h}");
    assert!(h.contains("Joins the parts."), "{h}");
    assert!(h.contains("`parts`"), "{h}");
}

#[test]
fn hover_on_a_var_local_shows_the_inferred_type() {
    let f = fixture("
//- p/A.java
package p;
import java.util.*;
class A {
  void g() {
    var $0m = new HashMap<String, List<Integer>>();
  }
}");
    let h = f.hover();
    assert!(h.contains("HashMap<String, List<Integer>> m"), "{h}");
}

// ------------------------------------------------------------------------- symbols

#[test]
fn workspace_symbols_rank_project_types_first() {
    let f = fixture("
//- p/OrderHeader.java
package p;
public class OrderHeader { public void build() {} }
//- p/OrderHeaderBuilder.java
package p;
public class OrderHeaderBuilder {}
");
    let hits = symbols::workspace_symbols(&f.db, "OrHe", 20);
    assert_eq!(hits.first().map(|h| h.name.as_str()), Some("OrderHeader"));
    assert!(hits.iter().any(|h| h.name == "OrderHeaderBuilder"));
}

// ------------------------------------------------------------------------- diagnostics

#[test]
fn semantic_diagnostics() {
    let f = fixture("
//- p/A.java
package p;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.function.Function;
import nope.Missing;
/** Uses {@link Set} in docs only. */
class A {
  List<String> l;
  Unknown u;
  java.util.Nope n;
}");
    let path = f.root.join("src/main/java/p/A.java");
    let ds = diagnostics::semantic(&f.db, &path, true, true);
    let text = std::fs::read_to_string(&path).unwrap();
    let mut got: Vec<(Severity, String, &str)> =
        ds.iter().map(|d| (d.severity, d.message.clone(), &text[d.range.start as usize..d.range.end as usize])).collect();
    got.sort();
    let mut want = vec![
        (Severity::Error, "Cannot resolve import `nope.Missing`".to_string(), "nope.Missing"),
        (Severity::Error, "Cannot resolve symbol `Unknown`".to_string(), "Unknown"),
        (Severity::Error, "Cannot resolve symbol `java.util.Nope`".to_string(), "java.util.Nope"),
        (Severity::Hint, "Unused import".to_string(), "import java.util.Map;"),
        (Severity::Hint, "Unused import".to_string(), "import java.util.function.Function;"),
        (Severity::Hint, "Unused import".to_string(), "import nope.Missing;"),
    ];
    want.sort();
    assert_eq!(got, want);
}

/// javac checks read the project's compiled classes, except for sources edited since
/// their build, which javac reads instead. Needs a JDK for release 25 (skipped without).
#[test]
fn javac_reads_compiled_classes_unless_the_source_is_newer() {
    use coffee_crab_ide::classes;
    use std::time::{Duration, SystemTime};
    let f = fixture("
//- p/Lib.java
package p;
public class Lib { public static int value() { return 1; } }
//- p/Use.java
package p;
class Use { int x = Lib.value(); }
");
    if f.db.jdk.as_ref().is_none_or(|j| j.version < 25) {
        eprintln!("skipped: no JDK 25");
        return;
    }
    let model = &f.db.model;
    let lib = f.root.join("src/main/java/p/Lib.java");
    let user = f.root.join("src/main/java/p/Use.java");
    let user_text = std::fs::read_to_string(&user).unwrap();
    let cache = coffee_crab_project::cache_dir(&f.root);
    let cfg = coffee_crab_ide::workspace::worker_config(&f.db, "256m").unwrap();
    let mut worker = coffee_crab_javac::Worker::start(&cfg).unwrap();
    let (id, _) = model.owner(&lib).unwrap();
    assert!(classes::needs_build(model, &cache, id));
    let before = SystemTime::now() - Duration::from_secs(3600);
    for s in classes::closure(model, id) {
        let rep = classes::build(model, &mut worker, &cache, s).unwrap();
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    }
    assert!(!classes::needs_build(model, &cache, id));
    let req = diagnostics::javac_request(&f.db, &user, &user_text, &[]).unwrap();
    let dir = coffee_crab_project::ProjectModel::cache_classes_dir(&cache, model.source_set(id));
    assert_eq!(req["classpath"][0].as_str(), Some(dir.to_str().unwrap()));
    let errors = |worker: &mut coffee_crab_javac::Worker| -> Vec<String> {
        let res = worker.request("diagnose", req.clone(), Duration::from_secs(120)).unwrap();
        diagnostics::parse_javac(&res, &user_text).into_iter().filter(|d| d.severity == Severity::Error).map(|d| d.message).collect()
    };
    assert_eq!(errors(&mut worker), Vec::<String>::new());
    // `value` renamed, but dated before the build: javac reads the (stale) class file
    std::fs::write(&lib, "package p;\npublic class Lib { public static int renamed() { return 1; } }\n").unwrap();
    std::fs::File::options().write(true).open(&lib).unwrap().set_modified(before).unwrap();
    assert_eq!(errors(&mut worker), Vec::<String>::new());
    // edited after the build: javac reads the source
    std::fs::File::options().write(true).open(&lib).unwrap().set_modified(SystemTime::now()).unwrap();
    let errs = errors(&mut worker);
    assert!(errs.iter().any(|e| e.contains("cannot find symbol")), "{errs:?}");
    worker.shutdown();
}
