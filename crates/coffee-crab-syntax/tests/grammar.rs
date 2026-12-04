//! Java 21-25 constructs that real projects rely on must parse without errors.

fn assert_parses(src: &str) {
    let tree = coffee_crab_syntax::parse(src, None);
    let errs = coffee_crab_syntax::syntax_errors(&tree, src);
    assert!(errs.is_empty(), "syntax errors: {errs:?}\n{}", tree.root_node().to_sexp());
}

#[test]
fn unnamed_lambda_params() {
    assert_parses("class A { void f() { g(_ -> 1); h((_, t) -> t); k((a, _) -> a); } }");
    let src = "class A { void f() { g(_ -> 1); } }";
    let tree = coffee_crab_syntax::parse(src, None);
    // `_` lexes as an identifier in an untyped lambda parameter position.
    assert!(tree.root_node().to_sexp().contains("(lambda_expression parameters: (identifier)"));
}

#[test]
fn flexible_constructor_body() {
    assert_parses(
        "class A extends B { A(int x) { if (x < 0) throw new IllegalArgumentException(); var y = x * 2; super(y); } }",
    );
}

#[test]
fn modern_constructs() {
    assert_parses(
        r#"
        sealed interface S permits R, Q {}
        record R(int a, String b) implements S {}
        non-sealed class Q implements S {}
        class T {
          int f(Object o) {
            if (o instanceof R(int a, var b) && a > 0) return a;
            return switch (o) {
              case R r when r.a() > 1 -> r.a();
              case Q q -> { yield 2; }
              case null, default -> 0;
            };
          }
          String t = """
              hello
              """;
          void g() { try { } catch (Exception _) { } for (var _ : java.util.List.of(1)) {} }
        }
        "#,
    );
}
