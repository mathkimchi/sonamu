//! `sonamu.reset()`, in a process of its own: it wipes what other tests define

use sonamu_command::{self as command, Value};
use sonamu_script::{Output, binding, eval, run_binding};
use std::time::Duration;

fn eval_all(code: &str) -> Result<Vec<Value>, String> {
    let (_handle, outputs) = eval(code.to_string(), || {});
    loop {
        match outputs.recv_timeout(Duration::from_secs(10)) {
            Ok(Output::Print(_)) => {}
            Ok(Output::Done(result)) => return result,
            Err(err) => panic!("`{code}` didn't end: {err}"),
        }
    }
}

#[test]
fn reset_from_an_eval_a_binding_and_init() {
    let dir = std::env::temp_dir().join(format!("sonamu-reset-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // its own reset would run it again, without end
    let init = "init_ran = true\nhas_type = reset_test_type ~= nil\nsonamu.reset()";
    std::fs::write(dir.join("init.luau"), init).unwrap();
    // SAFETY: the only test of this process
    unsafe { std::env::set_var("SONAMU_CONFIG", &dir) };
    command::declare("reset_test_type", &[]);
    let globals = || eval_all("return marker, init_ran, has_type");
    let fresh = Ok(vec![Value::Nil, Value::Bool(true), Value::Bool(true)]);

    assert!(eval_all("marker = 1; sonamu.reset()").is_ok());
    assert_eq!(globals(), fresh, "a fresh state, then init.luau");

    let logo = [false, false, false, true];
    let bind = "marker = 2; keymap.set({'logo'}, 'r', function() sonamu.reset() end)";
    assert!(eval_all(bind).is_ok());
    run_binding(binding(Some('r'), 0, logo).expect("bound"));
    assert_eq!(globals(), fresh, "from a binding too");
    assert_eq!(binding(Some('r'), 0, logo), None);

    std::fs::write(dir.join("init.luau"), [0xff]).unwrap();
    assert!(eval_all("sonamu.reset()").is_ok());
    let messages = eval_all("sonamu.messages()").unwrap()[0].to_string();
    assert!(messages.contains("init.luau"), "unreadable: {messages}");
    let _ = std::fs::remove_dir_all(dir);
}
