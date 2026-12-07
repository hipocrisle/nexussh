"""Runner-only white-box tests of actual history methods, never a cloned model.

Temporarily adds a cfg(test) module in the disposable checkout and restores the
file even on test failure. No production source changes or fake Tauri responses.
"""
import os,pathlib,subprocess
root=pathlib.Path(__file__).resolve().parents[1]
assert os.environ.get('GITHUB_ACTIONS')=='true','GitHub disposable runner required'
source=root/'desktop/src-tauri/src/history.rs';original=source.read_bytes()
try:
    module=(root/'tests/history_output_checks.rs').as_posix()
    source.write_bytes(original+('\n#[cfg(test)]\n#[path = r#"'+module+'"#]\nmod output_flow_checks;\n').encode())
    result=subprocess.run(['cargo','test','--locked','--manifest-path',str(root/'desktop/src-tauri/Cargo.toml'),'--lib','history::output_flow_checks','--','--nocapture'],timeout=900)
    if result.returncode:raise SystemExit(result.returncode)
finally:
    source.write_bytes(original)
    assert source.read_bytes()==original
