// EXPECT: COMPILER E0428
// ERR: __ATTEST_KIND_example_q_v1__
// MISUSE: the duplicate-definition error names the kind as text before the hex that keeps `a.b` and `a_b` apart.
use attest::Question;
#[derive(Question)] #[question(kind = "example.q.v1", output = ())] struct A(String);
#[derive(Question)] #[question(kind = "example.q.v1", output = ())] struct B(String);
fn main() {}
