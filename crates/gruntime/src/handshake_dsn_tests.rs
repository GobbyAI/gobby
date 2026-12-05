//! `interactive_dsn` renders the bytes Python's `_interactive_dsn` renders
//! (src/gobby/storage/interactive_credentials.py:431): the bootstrap URL parsed by libpq
//! (`conninfo_with_utc_session_timezone`, then `conninfo_to_dict`), the issued role and password
//! set with `dict.update`, and `make_conninfo("", **parsed)`.
//!
//! Each expected string was produced by Python with psycopg 3.3.4 (binary, libpq 18.0):
//!
//! ```python
//! parsed = conninfo_to_dict(conninfo_with_utc_session_timezone(url))
//! parsed.update(user=role, password=password)
//! make_conninfo("", **parsed)
//! ```
//!
//! The URLs, roles and passwords are synthetic.

use super::interactive_dsn;

/// `(bootstrap URL, role, password, Python's DSN)`.
const VECTORS: &[(&str, &str, &str, &str)] = &[
    // The recorder's shape: user and password in the URL keep libpq's first places.
    (
        "postgresql://gobby_test:pw@127.0.0.1:60892/gobby_test",
        "gobby_ix_role",
        "p4ss",
        "user=gobby_ix_role password=p4ss dbname=gobby_test host=127.0.0.1 port=60892 \
         options=-ctimezone=UTC",
    ),
    // Query parameters land in libpq's keyword order, not the URL's; an absent password is
    // appended last; existing options gain the timezone.
    (
        "postgresql://u@db.example:5432/hub?sslmode=disable&application_name=gobby%20daemon\
         &options=-c%20statement_timeout%3D5000&connect_timeout=10",
        "role_a",
        "pw",
        "user=role_a connect_timeout=10 dbname=hub host=db.example port=5432 \
         options='-c statement_timeout=5000 -ctimezone=UTC' application_name='gobby daemon' \
         sslmode=disable password=pw",
    ),
    // A timezone option, in any case, is kept as it is.
    (
        "postgresql://h/db?options=-c%20TimeZone%3DUTC",
        "role_b",
        "pw",
        "dbname=db host=h options='-c TimeZone=UTC' user=role_b password=pw",
    ),
    // Quote and backslash are escaped; whitespace quotes the value.
    (
        "postgresql://h/db",
        "role_c",
        "it's a\\pass word",
        "dbname=db host=h options=-ctimezone=UTC user=role_c password='it\\'s a\\\\pass word'",
    ),
    (
        "postgresql://h/db",
        "role_d",
        "tab\there",
        "dbname=db host=h options=-ctimezone=UTC user=role_d password='tab\there'",
    ),
    // An escaped quote without whitespace stays unquoted.
    (
        "postgresql://h/db",
        "role_e",
        "quote'only",
        "dbname=db host=h options=-ctimezone=UTC user=role_e password=quote\\'only",
    ),
    // An empty value is written as an empty quoted string.
    (
        "postgresql://h/db?application_name=",
        "role_f",
        "pw",
        "dbname=db host=h options=-ctimezone=UTC application_name='' user=role_f password=pw",
    ),
    (
        "postgresql://[::1]:5432/db",
        "role_g",
        "pw",
        "dbname=db host=::1 port=5432 options=-ctimezone=UTC user=role_g password=pw",
    ),
    // Percent-decoded path.
    (
        "postgresql://h/my%20db",
        "role_h",
        "pw",
        "dbname='my db' host=h options=-ctimezone=UTC user=role_h password=pw",
    ),
    (
        "postgresql://localhost",
        "role_i",
        "pw",
        "host=localhost options=-ctimezone=UTC user=role_i password=pw",
    ),
    // A query host overrides the empty URL host.
    (
        "postgresql:///db?host=/tmp/sock",
        "role_j",
        "pw",
        "dbname=db host=/tmp/sock options=-ctimezone=UTC user=role_j password=pw",
    ),
    // libpq reads `ssl=true` as `sslmode=require`.
    (
        "postgresql://h/db?ssl=true",
        "role_k",
        "pw",
        "dbname=db host=h options=-ctimezone=UTC sslmode=require user=role_k password=pw",
    ),
    (
        "postgres://h:5433/db?target_session_attrs=read-write&keepalives=1",
        "role_l",
        "pw",
        "dbname=db host=h port=5433 options=-ctimezone=UTC keepalives=1 \
         target_session_attrs=read-write user=role_l password=pw",
    ),
    // A URL password without a user keeps its place and the user is appended; the host is
    // percent-decoded; `+` is not a space.
    (
        "postgresql://:old@my%2Dhost/db?application_name=a+b",
        "role_m",
        "pw",
        "password=pw dbname=db host=my-host options=-ctimezone=UTC application_name=a+b \
         user=role_m",
    ),
    // An empty query, one trailing `&`, an empty port and an empty URL password add nothing; a
    // path's trailing slash stays in the database name.
    (
        "postgresql://h/db?",
        "r",
        "pw",
        "dbname=db host=h options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://h/db?sslmode=disable&",
        "r",
        "pw",
        "dbname=db host=h options=-ctimezone=UTC sslmode=disable user=r password=pw",
    ),
    (
        "postgresql://h:/db",
        "r",
        "pw",
        "dbname=db host=h options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://h/db/",
        "r",
        "pw",
        "dbname=db/ host=h options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://u:@h/db",
        "r",
        "pw",
        "user=r dbname=db host=h options=-ctimezone=UTC password=pw",
    ),
    // The authority as libpq reads it: the port's text is kept as written, and a host list keeps
    // one host and one port element per comma, empty elements included.
    (
        "postgresql://localhost:05432/db",
        "r",
        "pw",
        "dbname=db host=localhost port=05432 options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://h:port/db",
        "r",
        "pw",
        "dbname=db host=h port=port options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://h:99999/db",
        "r",
        "pw",
        "dbname=db host=h port=99999 options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://h1:5432,h2:5433/db",
        "r",
        "pw",
        "dbname=db host=h1,h2 port=5432,5433 options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://u:pw@h1:5432,h2:5433/db?sslmode=disable",
        "r",
        "pw",
        "user=r password=pw dbname=db host=h1,h2 port=5432,5433 options=-ctimezone=UTC \
         sslmode=disable",
    ),
    (
        "postgresql://h1,h2/db",
        "r",
        "pw",
        "dbname=db host=h1,h2 port=, options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://h1:5432,h2/db",
        "r",
        "pw",
        "dbname=db host=h1,h2 port=5432, options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://h1,h2:5433/db",
        "r",
        "pw",
        "dbname=db host=h1,h2 port=,5433 options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://h1:,h2:5433/db",
        "r",
        "pw",
        "dbname=db host=h1,h2 port=,5433 options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://h1,,h2/db",
        "r",
        "pw",
        "dbname=db host=h1,,h2 port=,, options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://,h2/db",
        "r",
        "pw",
        "dbname=db host=,h2 port=, options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://h1:5432,/db",
        "r",
        "pw",
        "dbname=db host=h1, port=5432, options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://[::1]:5432,[fe80::1]:5433/db",
        "r",
        "pw",
        "dbname=db host=::1,fe80::1 port=5432,5433 options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://[::1],h2:5433/db",
        "r",
        "pw",
        "dbname=db host=::1,h2 port=,5433 options=-ctimezone=UTC user=r password=pw",
    ),
    // The joined host list is percent-decoded as one value, so an encoded comma becomes a
    // separator.
    (
        "postgresql://h%2C1:5432/db",
        "r",
        "pw",
        "dbname=db host=h,1 port=5432 options=-ctimezone=UTC user=r password=pw",
    ),
    // libpq has no fragment: `#` belongs to the database name.
    (
        "postgresql://h/db#frag",
        "r",
        "pw",
        "dbname=db#frag host=h options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://h:5432?dbname=x",
        "r",
        "pw",
        "dbname=x host=h port=5432 options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://h?dbname=x",
        "r",
        "pw",
        "dbname=x host=h options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://",
        "r",
        "pw",
        "options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql:///db",
        "r",
        "pw",
        "dbname=db options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgres://h/db",
        "r",
        "pw",
        "dbname=db host=h options=-ctimezone=UTC user=r password=pw",
    ),
    (
        "postgresql://u@h/db",
        "r",
        "pw",
        "user=r dbname=db host=h options=-ctimezone=UTC password=pw",
    ),
    (
        "postgresql://h/d%20b",
        "r",
        "pw",
        "dbname='d b' host=h options=-ctimezone=UTC user=r password=pw",
    ),
];

#[test]
fn interactive_dsn_renders_pythons_conninfo_bytes() {
    let mut mismatches = Vec::new();
    for (url, role, password, expected) in VECTORS {
        let rendered = interactive_dsn(url, role, password).ok();
        if rendered.as_deref() != Some(*expected) {
            mismatches.push(format!(
                "{url}\n  expected {expected}\n  rendered {rendered:?}"
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} of {} DSNs differ from Python's make_conninfo bytes:\n{}",
        mismatches.len(),
        VECTORS.len(),
        mismatches.join("\n")
    );
}

#[test]
fn interactive_dsn_refuses_what_libpq_refuses() {
    for url in [
        "postgresql://h/db?not_a_keyword=1",
        "postgresql://h/db?ssl=false",
        "postgresql://h/db?application_name=%zz",
        "postgresql://h/db?application_name=%00",
        "postgresql://h/db?&sslmode=disable",
        "postgresql://h/db?sslmode=disable&&keepalives=1",
        "postgresql://h/db?application_name=a=b",
        "POSTGRESQL://h/db",
        "postgresql://[::1/db",
        "postgresql://[]/db",
        "postgresql://[::1]x/db",
        "not a url",
    ] {
        assert!(
            interactive_dsn(url, "role", "pw").is_err(),
            "{url} must be refused"
        );
    }
}
