"""Package/verify owned debug tools for test-only reuse; never publish an app."""
import argparse,hashlib,json,pathlib,shutil,subprocess,sys
root=pathlib.Path(__file__).resolve().parents[1];out=root/'.native-owned'
def digest(path):return hashlib.sha256(path.read_bytes()).hexdigest()
def source():
 paths=subprocess.check_output(['git','ls-files','-z','desktop/src-tauri/src','desktop/src-tauri/Cargo.toml','desktop/src-tauri/Cargo.lock','desktop/src-tauri/build.rs','desktop/src-tauri/tauri.conf.json','desktop/src-tauri/capabilities'],cwd=root).decode().split('\0')
 return hashlib.sha256(json.dumps([(p,digest(root/p)) for p in paths if p],separators=(',',':')).encode()).hexdigest()
parser=argparse.ArgumentParser();parser.add_argument('mode',choices=['package','verify']);args=parser.parse_args();suffix='.exe' if sys.platform=='win32' else ''
if args.mode=='package':
 out.mkdir(exist_ok=True)
 for name,src in [('nexussh',root/('desktop/src-tauri/target/debug/nexussh'+suffix)),('tauri-driver',pathlib.Path(shutil.which('tauri-driver') or 'not-found'))]:
  target=out/(name+suffix);shutil.copy2(src,target)
  if sys.platform=='linux':subprocess.run(['strip','--strip-debug',str(target)],check=True)
 result={'platform':sys.platform,'source':source(),'files':{p.name:digest(p) for p in out.iterdir() if p.is_file()}}
 (out/'PROVENANCE.json').write_text(json.dumps(result,indent=2))
else:
 result=json.loads((out/'PROVENANCE.json').read_text());assert result['platform']==sys.platform and result['source']==source(),'Compiled backend does not match current source'
 assert set(result['files'])=={'nexussh'+suffix,'tauri-driver'+suffix}
 for name,sha in result['files'].items():
  p=out/name;assert p.is_file() and not p.is_symlink() and digest(p)==sha
  if sys.platform=='linux':p.chmod(0o700)
print(json.dumps({'verified_source':source(),'platform':sys.platform}))
