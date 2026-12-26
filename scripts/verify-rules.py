"""Apply Verus contracts to the exact pure decision functions compiled by Connect.
This check fails if a new rule has no specification, or a required rule vanishes.
"""
from pathlib import Path
import argparse, hashlib, json, lzma, os, subprocess, re, sys, shutil, tempfile
root=Path(__file__).resolve().parents[1]
rules=root/'crates/client/src/rules.rs'
raw=rules.read_bytes()
source=raw.decode('utf-8')
cli=argparse.ArgumentParser()
cli.add_argument('--binary', type=Path)
cli.add_argument('--build', type=int)
cli.add_argument('--packed', action='store_true', help='also require the matching XZ archive')
args=cli.parse_args()
if args.packed and args.binary is None: cli.error('--packed requires --binary')
if (args.binary is None) != (args.build is None):
    cli.error('--binary and --build go together')
specs={
'panel_pauses_input':[
    '!host ==> r',
    'disconnect ==> r',
    'host && !disconnect ==> !r',
],
'log_upload_allowed':[
    'r ==> online && approved && ready && idle',
    '!online || !approved || !ready || !idle ==> !r',
    'online && approved && ready && idle ==> r',
],
'receipt_accepted':[
    'r ==> accepted && matches_package',
    '!accepted || !matches_package ==> !r',
    'accepted && matches_package ==> r',
],
'effect_hold':[
    'r <= requested && r <= 26',
    '!enhanced ==> r <= 12',
    'stop ==> r == 0',
    '!stop && requested <= 12 ==> r == requested',
    '!stop && enhanced && requested <= 26 ==> r == requested',
    '!stop && !enhanced && requested > 12 ==> r == 12',
    '!stop && enhanced && requested > 26 ==> r == 26',
],
'trial_allowed':[
    'r ==> host && sound && pads && share && !stopped && !shield',
    '!host || !sound || !pads || !share || stopped || shield ==> !r',
    'host && sound && pads && share && !stopped && !shield ==> r',
],
'disconnect_confirmed':[
    '!active || !open || !prompt || !requested ==> !r',
    'active && open && prompt && requested ==> r',
],
'effects_allowed':[
    'r ==> sound && pads && publish && bound',
    '!sound || !pads || !publish || !bound ==> !r',
    'sound && pads && publish && bound ==> r',
],
'tunnel_allowed': [
    'r ==> active && agreed && sender != receiver && source == sender && dest == receiver && !loopback',
    '!active || !agreed || source != sender || dest != receiver || sender == receiver || loopback ==> !r',
    'active && agreed && sender != receiver && source == sender && dest == receiver && !loopback ==> r',
],
'input_allowed': [
    'r ==> active && host && paired && consent && fresh && received == current',
    '(!active || !host || !paired || !consent || !fresh || received != current) ==> !r',
    'active && host && paired && consent && fresh && received == current ==> r',
],
'media_allowed': [
    'udp || tcp ==> r',
    'r && !udp && !tcp ==> relay && elapsed_ms >= grace_ms',
    'relay && elapsed_ms >= grace_ms ==> r',
],
'tcp_preferred': [
    'udp_lan || !tcp_live ==> !r',
    'tcp_live && !udp_direct && !udp_lan ==> r',
    'udp_direct && (!radio || udp_ms as int + 5 < tcp_ms as int) ==> !r',
    'tcp_live && !udp_lan && udp_direct && radio && tcp_ms as int <= udp_ms as int + 5 ==> r',
],
'nearby_allowed': [
    '!requested || !agreed || !peer || lan || stopped ==> !r',
    'requested && agreed && peer && !lan && !stopped ==> r',
],
'mapping_allowed': [
    'r ==> private_address && !stopped && own_interface && private_gateway',
    'private_address && !stopped && own_interface && private_gateway ==> r',
],
'bounded': [
    'r <= local && r <= peer && r <= maximum',
    'manual > 0 ==> r <= manual',
    'manual == 0 ==> r <= auto',
    'manual > 0 && manual <= local && manual <= peer && manual <= maximum ==> r == manual',
    'manual == 0 && auto <= local && auto <= peer && auto <= maximum ==> r == auto',
    'r == (if manual == 0 { auto } else { manual }) || r == local || r == peer || r == maximum',
],
'budget': [
    'r <= ceiling',
    'floor <= ceiling ==> r >= floor',
    'floor > ceiling ==> r == ceiling',
    'floor <= old && congested ==> r <= old',
    'floor <= old && old <= ceiling && congested && old >= 4 && old > floor ==> r < old',
    '!congested && stable && old < ceiling ==> r > old',
    'floor <= old && old <= ceiling && !congested && !stable ==> r == old',
    '''{ let low = if floor <= ceiling { floor as int } else { ceiling as int };
         let x = if old < low { low } else if old > ceiling { ceiling as int } else { old as int };
         let step = if x / 12 == 0 { 1int } else { x / 12 };
         let down = x - x / 4;
         let up = x + step;
         r as int == (if congested { if down < low { low } else { down } }
                       else if stable { if up > ceiling { ceiling as int } else { up } }
                       else { x }) }''',
],
'install_allowed': [
    'r ==> valid_signature && valid_content && idle && installed < offered',
    '!valid_signature || !valid_content || !idle || installed >= offered ==> !r',
    'valid_signature && valid_content && idle && offered > installed ==> r',
],
'slot_allowed': [
    'r ==> index < 4',
    'index >= 4 ==> !r',
    *[f'index == {i} ==> (r == ((occupied & {2**i}u8) == 0))' for i in range(4)],
],
'motor_allowed': [
    'r ==> granted && focused && attached != 0 && requested == attached',
    'requested != attached || requested == 0 || !granted || !focused ==> !r',
    'granted && focused && requested == attached && attached != 0 ==> r',
],
'fresh':[
    'r ==> stamp != 0 && stamp <= now && now < stamp + 1300',
    'stamp == 0 || stamp > now || now >= stamp + 1300 ==> !r',
    'r == (stamp != 0 && stamp <= now && (now as int) - (stamp as int) < 1300)',
],
'chat_send': [
    'composing || !has_text || (!clicked && (!enter || modifier)) ==> !r',
    'clicked && !composing && has_text ==> r',
    'enter && !modifier && !composing && has_text ==> r',
],
}
names=set()
unique=[]
def decorate(m):
    fn=m['name']
    if fn in names or fn not in specs:
        raise RuntimeError(f'duplicate or unverified function: {fn}')
    names.add(fn)
    sig=m['signature']
    params=sig[sig.index('(')+1:sig.rindex(')')].strip().rstrip(',')
    ty=m['ty']
    clauses=',\n        '.join('('+s+')' for s in specs[fn])
    second=re.sub(r'\br\b','r2',clauses)
    # Independently check that there is at most one valid answer for every
    # input. The executable proof establishes existence, including extremes.
    unique.append(f'''proof fn unique_{fn}({params}, r: {ty}, r2: {ty})
    requires
        {clauses},
        {second},
    ensures r == r2,
{{}}
''')
    return sig+'(r: '+ty+')\n    ensures\n        '+clauses+',\n{'
pattern=r'(?P<signature>pub\s+fn\s+(?P<name>\w+)\s*\([^{}]*?\)\s*->\s*)(?P<ty>bool|u32|u64)\s*\{'
checked=re.sub(pattern,decorate,source)
# Concrete bit-vector identities assist the integer solver; these are proved
# by Z3, not postulated, and are ghost statements erased from executable code.
body='index < 4 && (occupied & (1u8 << index)) == 0'
if body in checked:
    proof='proof {\n' + ''.join(
        f'        assert((1u8 << {i}u32) == {1<<i}u8) by (bit_vector);\n' for i in range(4)) + '    }\n    '
    checked=checked.replace(body,proof+body)
if set(specs)!=names or len(names)!=len(re.findall(r'\bfn\b',re.sub(r'//[^\n]*','',source))):
    sys.exit('specifications and production rules must match')
if re.search(r'#|(?:[a-zA-Z_]\w*)\s*!\s*[\[({]|\b(?:unsafe|extern|assume|admit|axiom|proof|spec|uninterp)\b',source):
    sys.exit('unsupported syntax in production rules')

def check_release():
    marker=b'Connect-Rules-v1-'+hashlib.sha256(b'\x00'.join([
        raw, ','.join(sorted(names)).encode(), str(args.build).encode()])).hexdigest().encode()
    exe=args.binary.read_bytes()
    if marker not in exe:
        sys.exit('release does not match verified rule source, functions or build')
    target=Path(os.environ.get('CARGO_TARGET_DIR',root/'build/target'))
    built=target/'x86_64-pc-windows-msvc/release/Connect.exe'
    deps=built.with_suffix('.d').read_text(encoding='utf-8').splitlines()[0]
    inputs={Path(s.replace('\\ ', ' ')) for s in re.split(r'(?<!\\) ',deps)[1:]}
    if not {rules, rules.with_name('main.rs')} <= inputs or built.read_bytes()!=exe:
        sys.exit('client or its compilation inputs do not match the release')
    if args.packed:
        # Verify the exact compressed variant offered to old clients as well.
        unpacker=lzma.LZMADecompressor(format=lzma.FORMAT_XZ,memlimit=24<<20)
        packed=args.binary.with_suffix('.xz').read_bytes()
        if (unpacker.decompress(packed,max_length=len(exe)+1)!=exe
                or not unpacker.eof or unpacker.unused_data):
            sys.exit('compressed release mismatch')
    print('Verified build',args.build,'rules SHA256',hashlib.sha256(raw).hexdigest(),
          'EXE SHA256',hashlib.sha256(exe).hexdigest(),flush=True)

if args.binary is not None:
    check_release()
work=root/'build/verification'
work.mkdir(parents=True,exist_ok=True)
program='use vstd::prelude::*;\nverus!{\n'+checked+'\n'+'\n'.join(unique)+'\n}\nfn main() {}\n'
env=os.environ.copy()
home=Path(os.environ.get('CONNECT_VERUS_HOME', root/'build/verus-tools')).resolve()
if (home/'rustup').exists():
    env['RUSTUP_HOME']=str(home/'rustup')
    # "cargo run" exports the compiler used for the publisher. Verus ships
    # with a different, pinned local default. Never fetch another toolchain.
    env.pop('RUSTUP_TOOLCHAIN',None)
    env['RUSTUP_AUTO_INSTALL']='0'
tool=home/'verus-x86-win/verus.exe'
if not tool.exists():tool=shutil.which("verus")
if not tool:sys.exit("Verus is required")
print(f'Verifying {len(names)} production rules, {sum(map(len,specs.values()))} postconditions',flush=True)
with tempfile.TemporaryDirectory(dir=work) as run:
    code=Path(run)/'connect_contracts.rs'
    code.write_bytes(program.encode())
    proc=subprocess.run([str(tool),'--no-cheating','--output-json','--time-expanded',str(code)],
                        cwd=run,env=env,stdout=subprocess.PIPE,timeout=120)
    if proc.returncode:
        print(proc.stdout.decode(errors='replace')[:2000],file=sys.stderr)
        sys.exit(proc.returncode)
    if code.read_bytes()!=program.encode() or raw!=rules.read_bytes():
        sys.exit('verification inputs changed during the check')
    report=json.loads(proc.stdout)
    result=report['verification-results']
    if not result['success'] or not result['is-verifying-entire-crate'] or result['errors']!=0:
        sys.exit('incomplete Verus check')
    proven={x['def-path'] for module in report['times-ms']['smt']['smt-run-module-times']
            for x in module['function-breakdown'] if x['success']}
    required=names | {'unique_'+name for name in names}
    if not required<=proven:
        sys.exit('missing Verus results: '+', '.join(sorted(required-proven)))
    (work/code.name).write_bytes(program.encode())
    print(f"Verified {len(names)} executable decisions and {len(unique)} uniqueness proofs, "
          f"{result['verified']} total checks, 0 errors",flush=True)
