// A repeated attribute is an error, not "the last one wins", whether in one `#[tisqlx(...)]`
// or in several.

#[derive(tisqlx::FromRow)]
struct InOne {
    #[tisqlx(rename = "a", rename = "b")]
    a: i32,
}

#[derive(tisqlx::FromRow)]
struct InTwo {
    #[tisqlx(default)]
    #[tisqlx(default)]
    a: i32,
}

#[derive(tisqlx::FromRow)]
#[tisqlx(rename_all = "snake_case")]
#[tisqlx(rename_all = "camelCase")]
struct Container {
    a: i32,
}

#[derive(tisqlx::Type)]
enum Variant {
    #[tisqlx(rename = "x", rename = "y")]
    A,
}

fn main() {}
