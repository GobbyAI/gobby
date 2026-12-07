use gobby_sessions::open_tool_errors::normalize_open_tool_error_records;
use serde_json::Value;

#[test]
fn open_tool_errors_match_python() -> Result<(), serde_json::Error> {
    let cases: Vec<(String, Value)> = serde_json::from_str(
        r#"[
  [
    "non-list",
    {
      "tool": "read"
    }
  ],
  [
    "empty",
    []
  ],
  [
    "legacy and bad dates",
    [
      null,
      17,
      "stale",
      {
        "tool_name": "read",
        "message": "old",
        "timestamp": "2026-01-02T00:00:00Z"
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "missing",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "malformed",
        "first_at": "2026-02-30T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "naive",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00",
        "count": 1
      }
    ]
  ],
  [
    "normalization and duplicate ordering",
    [
      {
        "error_id": "legacy-id",
        "tool": " \t##read ",
        "target_key": "\u0000x\n",
        "error": " ```bad\ntext ",
        "first_at": "20260102T010000+0100",
        "last_at": "2026-01-02T00:00:02.800000Z",
        "count": " 1_234 "
      },
      {
        "tool": " \t##read ",
        "target_key": "\u0000x\n",
        "error": "second",
        "first_at": "2026-01-02 00:00:00+00:00",
        "last_at": "2026-01-02T01:00:02.100000+01:00",
        "count": -9
      },
      {
        "tool": " \t##read ",
        "target_key": "\u0000x\n",
        "error": "third",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:02.100000Z",
        "count": true
      },
      {
        "tool": "read",
        "target_key": "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        "error": "\t",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:01Z",
        "count": 100000000000000000000
      },
      {
        "tool": 7,
        "target_key": null,
        "error": false,
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:03Z",
        "count": 2.9
      },
      {
        "tool": "write",
        "target_key": "y",
        "error": "~~~bad",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:04Z",
        "count": "99999999999999999999999"
      }
    ]
  ],
  [
    "newest ten with stable ties",
    [
      {
        "tool": "read",
        "target_key": "x",
        "error": "record 11",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:09Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "record 0",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "record 9",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:09Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "record 3",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:03Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "record 2",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:02Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "record 6",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:06Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "record 1",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:01Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "record 5",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:05Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "record 10",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:10Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "record 4",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:04Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "record 8",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:08Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "record 7",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:07Z",
        "count": 1
      }
    ]
  ],
  [
    "Python string conversion",
    [
      {
        "tool": 1.5,
        "target_key": 1.5,
        "error": 1.5,
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": 1e20,
        "target_key": 1e20,
        "error": 1e20,
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": [
          1,
          "a",
          null,
          true
        ],
        "target_key": [
          1,
          "a",
          null,
          true
        ],
        "error": [
          1,
          "a",
          null,
          true
        ],
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": {
          "k": "v'q"
        },
        "target_key": {
          "k": "v'q"
        },
        "error": {
          "k": "v'q"
        },
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "  é猫 \t",
        "target_key": "  é猫 \t",
        "error": "  é猫 \t",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": [
          "outer",
          {
            "nested": "a\u0001b\n"
          }
        ],
        "target_key": [
          "outer",
          {
            "nested": "a\u0001b\n"
          }
        ],
        "error": [
          "outer",
          {
            "nested": "a\u0001b\n"
          }
        ],
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      }
    ]
  ],
  [
    "count conversions",
    [
      {
        "tool": "read",
        "target_key": "x",
        "error": "count 0",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": "2.9"
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "count 1",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": "abc"
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "count 2",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": "+5"
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "count 3",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": " -7 "
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "count 4",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": "١٢"
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "count 5",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": null
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "count 6",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": -3.5
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "count 7",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1e300
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "count 8",
        "first_at": "2026-01-02T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": {}
      }
    ]
  ],
  [
    "ISO timestamp variants",
    [
      {
        "tool": "read",
        "target_key": "x",
        "error": "date 0",
        "first_at": 4,
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "date 1",
        "first_at": "2026-01-02",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "date 2",
        "first_at": "2026-W01-5T00:00:00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "date 3",
        "first_at": "2026-01-02T00:00:00,5Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "date 4",
        "first_at": "2026-01-02T00Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "date 5",
        "first_at": "2026-01-02t00:00:00z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "date 6",
        "first_at": "2026-01-02T00:00:00+01:00:30",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "date 7",
        "first_at": "2026-01-02T00:00:00-00:00",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "date 8",
        "first_at": "2026-01-02T00.5Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "date 9",
        "first_at": "2026-01-02T00:00.5Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "date 10",
        "first_at": "2026-01-02T0000,5Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "date 11",
        "first_at": "2026-01-02T00:00:00+01:00.5",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      },
      {
        "tool": "read",
        "target_key": "x",
        "error": "date 12",
        "first_at": "2026-01-02T00:00:00.5Z",
        "last_at": "2026-01-02T00:00:00Z",
        "count": 1
      }
    ]
  ]
]"#,
    )?;
    // These JSON literals were emitted by Python 3.13 in case order.
    let expected = [
        r#"[]"#,
        r#"[]"#,
        r#"[]"#,
        r#"[{"error_id":"error-0bab8f5a","tool":"read","target_key":"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx…#b1790cfd","error":"","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:01+00:00","count":999999},{"error_id":"error-46a37d1a","tool":"\\#\\#read","target_key":"x","error":"second","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:02+00:00","count":1},{"error_id":"error-46a37d1a","tool":"\\#\\#read","target_key":"x","error":"third","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:02+00:00","count":1},{"error_id":"error-46a37d1a","tool":"\\#\\#read","target_key":"x","error":"\\```bad text","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:02+00:00","count":1234},{"error_id":"error-99e40ae6","tool":"7","target_key":"None","error":"False","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:03+00:00","count":2},{"error_id":"error-9b5c52ad","tool":"write","target_key":"y","error":"\\~~~bad","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:04+00:00","count":999999}]"#,
        r#"[{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"record 2","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:02+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"record 3","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:03+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"record 4","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:04+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"record 5","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:05+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"record 6","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:06+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"record 7","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:07+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"record 8","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:08+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"record 11","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:09+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"record 9","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:09+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"record 10","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:10+00:00","count":1}]"#,
        r#"[{"error_id":"error-0a334bdb","tool":"1.5","target_key":"1.5","error":"1.5","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-b0dc5a87","tool":"1e+20","target_key":"1e+20","error":"1e+20","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-96e8c49c","tool":"[1, 'a', None, True]","target_key":"[1, 'a', None, True]","error":"[1, 'a', None, True]","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-7f057d55","tool":"{'k': \"v'q\"}","target_key":"{'k': \"v'q\"}","error":"{'k': \"v'q\"}","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-af73ce11","tool":"é猫","target_key":"é猫","error":"é猫","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-635fdfaf","tool":"['outer', {'nested': 'a\\x01b\\n'}]","target_key":"['outer', {'nested': 'a\\x01b\\n'}]","error":"['outer', {'nested': 'a\\x01b\\n'}]","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1}]"#,
        r#"[{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"count 0","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"count 1","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"count 2","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":5},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"count 3","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"count 4","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":12},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"count 5","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"count 6","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"count 7","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":999999},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"count 8","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1}]"#,
        r#"[{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"date 2","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"date 3","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"date 4","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"date 6","first_at":"2026-01-01T22:59:30+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"date 7","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"date 8","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"date 9","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"date 10","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"date 11","first_at":"2026-01-01T22:59:59+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1},{"error_id":"error-c2c58704","tool":"read","target_key":"x","error":"date 12","first_at":"2026-01-02T00:00:00+00:00","last_at":"2026-01-02T00:00:00+00:00","count":1}]"#,
    ];

    assert_eq!(cases.len(), expected.len());
    for ((name, raw), expected) in cases.into_iter().zip(expected) {
        let actual: Vec<Value> = normalize_open_tool_error_records(&raw)
            .iter()
            .map(|record| record.to_json())
            .collect();
        assert_eq!(
            actual,
            serde_json::from_str::<Vec<Value>>(expected)?,
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn open_tool_errors_drop_out_of_range_instants() {
    let record = |first_at: &str| {
        serde_json::json!({
            "tool": "read",
            "target_key": "x",
            "error": first_at,
            "first_at": first_at,
            "last_at": "2026-01-02T00:00:00Z",
            "count": 1,
        })
    };
    let valid = "2026-01-02T00:00:00Z";
    let raw = Value::Array(vec![
        record("0001-01-01T00:00:00+01:00"),
        record(valid),
        record("9999-12-31T23:59:59-01:00"),
    ]);

    let normalized = normalize_open_tool_error_records(&raw);
    let errors: Vec<&str> = normalized
        .iter()
        .map(|record| record.error.as_str())
        .collect();
    assert_eq!(errors, [valid]);
}
