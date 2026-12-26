r"""Run from PowerShell after . .\scripts\env.ps1. No production credentials."""
import json, csv, datetime, gzip, ipaddress, os, pathlib, socket, subprocess, sys, tempfile, time
root=pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0,str(root/'build/tools'))
from cryptography import x509
from cryptography.hazmat.primitives.asymmetric import ec,ed25519
from cryptography.hazmat.primitives import hashes,serialization as ser

def setup(work):
    if os.name=='nt':
        sid=next(csv.reader([subprocess.check_output(['whoami','/user','/fo','csv','/nh'],encoding='mbcs').strip()]))[-1]
        subprocess.run(['icacls',str(work),'/inheritance:r','/grant:r',f'*{sid}:(OI)(CI)F'],stdout=subprocess.DEVNULL,check=True)
    conf=work/'config'
    conf.mkdir()
    (work/'data').mkdir()
    with socket.socket() as s, socket.socket(type=socket.SOCK_DGRAM) as udp:
        s.bind(('127.0.0.1',0))
        port=s.getsockname()[1]
        udp.bind(('127.0.0.1',port))
    (work/'port').write_text(str(port))
    (conf/'address').write_text('127.0.0.1')
    owner=ed25519.Ed25519PrivateKey.generate()
    (work/'owner.test').write_bytes(owner.private_bytes_raw())
    (conf/'owner.pub').write_bytes(owner.public_key().public_bytes_raw())
    (conf/'updates.pub').write_bytes(ed25519.Ed25519PrivateKey.generate().public_key().public_bytes_raw())
    key=ec.generate_private_key(ec.SECP256R1())
    now=datetime.datetime.now(datetime.timezone.utc)
    name=x509.Name([x509.NameAttribute(x509.NameOID.COMMON_NAME,'Loopback QA')])
    cert=(x509.CertificateBuilder().subject_name(name).issuer_name(name).public_key(key.public_key())
          .serial_number(x509.random_serial_number()).not_valid_before(now-datetime.timedelta(minutes=1))
          .not_valid_after(now+datetime.timedelta(hours=1))
          .add_extension(x509.SubjectAlternativeName([x509.IPAddress(ipaddress.ip_address('127.0.0.1'))]),False)
          .sign(key,hashes.SHA256()))
    (conf/'node.der').write_bytes(cert.public_bytes(ser.Encoding.DER))
    (conf/'tls.key').write_bytes(key.private_bytes(ser.Encoding.DER,ser.PrivateFormat.PKCS8,ser.NoEncryption()))
    return port

def run():
    os.chdir(root)
    target=pathlib.Path(os.environ.get('CARGO_TARGET_DIR',root/'build/target')).resolve()
    env=dict(os.environ,CARGO_TARGET_DIR=str(target))
    def cargo(*args,timeout=900):
        subprocess.run(['cargo',*args],check=True,timeout=timeout,env=env)
    cargo('build','--locked','-p','connect-node')
    with tempfile.TemporaryDirectory(prefix='connect-loopback-',dir=root/'build/tmp') as temp:
        work=pathlib.Path(temp)
        port=setup(work)
        if 'CONNECT_QA_RELAY' in env and 'CONNECT_QA_UNSHAPED' not in env:
            with socket.socket() as probe:
                probe.bind(('127.0.0.1',0))
                env['CONNECT_QA_DELAY_PORT']=str(probe.getsockname()[1])
        env.update(CONNECT_ISOLATED_QA=str(work),CONNECT_CONFIG=str(work/'config'),CONNECT_DATA=str(work/'data'))
        env['RUNTIME_DIRECTORY']=str(work/'run')
        node=str(target/'debug/connect-node.exe')
        cfg=json.loads((root/'crates/node/node.example.json').read_text())
        cfg.update(port=port,quic_discovery=True,allow_join=True,reports=True,diagnostics=True,rendezvous=True,updates=True)
        (work/'config/node.json').write_text(json.dumps(cfg))
        subprocess.run([node,'init'],env=env,cwd=work,check=True)
        subprocess.run([node,'export'],env=env,cwd=work,check=True)
        env['CONNECT_PROFILE']=str(work/'config/client.json')
        with subprocess.Popen([node,'serve'],env=env,cwd=work) as server:
            try:
                for _ in range(80):
                    if server.poll() is not None: raise RuntimeError('QA node stopped')
                    try:
                        with socket.create_connection(('127.0.0.1',port),timeout=.08): break
                    except OSError: time.sleep(.03)
                else: raise RuntimeError('no local QA node')
                if 'CONNECT_QA_RELAY' in env:
                    cargo('test','--locked','-p','connect-client','--features','diagnostics','--bin','Connect',
                          'session::integration::relay_lab::campus_video','--','--ignored','--exact','--nocapture',
                          timeout=300)
                    return
                for which,case in [
                    (['--bin','Connect'],'engine::check_integration::four_clients'),
                    (['--bin','Connect'],'engine::tests::live_report_receipts'),
                    (['--bin','Connect'],'ui::policy::tests::live_node_policy'),
                    (['--bin','Connect'],'session::integration::consent_chat_quality_and_swap')]:
                    if 'CONNECT_QA_POLICY_ONLY' in env and not case.endswith('live_node_policy'): continue
                    if 'CONNECT_QA_DIRECT_ONLY' in env and not case.endswith('swap'): continue
                    features=['--features','diagnostics']
                    cargo('test','--locked','-p','connect-client',*features,*which,case,'--','--ignored','--exact','--nocapture')
                    if case.endswith('four_clients') and 'CONNECT_QA_CLIENTS' in env: break
                    if case.endswith('receipts'):
                        device,stamp=(work/'report-fixture.txt').read_text().split()
                        reports=list((work/'data/reports').glob('*.log.gz'))
                        if len(reports)!=1 or reports[0].name!=device+'.log.gz': raise RuntimeError('unexpected archive')
                        actual=gzip.decompress(reports[0].read_bytes()).decode()
                        expected=(f'{stamp} viewer_offer\n{stamp} stream_ready\n{stamp} V4 rtt_ms=34 loss_permille=31 kbps=8000 1280x720@60 HEVC AMD AMF fps=60 encode_us=2085 decode_us=301 hw=1 hdr=0 pads=0 enhanced=0\n{int(stamp)+1} peer_end\n')
                        expected+=f'{int(stamp)+2} update_failed stage=backup win32=32\n'
                        if actual!=expected: raise RuntimeError('archive mismatch')
                        print('Verified one gzip, 5 unique ordered rows, idle update error, no audio/private data',flush=True)
            finally:
                if server.poll() is None: server.terminate()
                server.wait(timeout=8)
if __name__=='__main__':
    run()
