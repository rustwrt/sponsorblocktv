import copy,hashlib,json,subprocess,tempfile,unittest
from pathlib import Path
import release_gate as g
import trial_manifest as trial
ROOT=Path(__file__).resolve().parents[1]
class GateTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory();self.addCleanup(self.tmp.cleanup)
        self.root=Path(self.tmp.name);self.assets=self.root/'assets';self.assets.mkdir()
        self.matrix=ROOT/'ci/openwrt-matrix.json'
        self.manifest={'schema':1,'channel':'stable','repository':'rustwrt/sponsorblocktv-core','core_version':'0.2.0','build_revision':1,'protocol_api':1,'tag':'core-v0.2.0-r1','source_sha':'1'*40,'matrix_sha256':g.digest(self.matrix),'signing_key_id':'2'*64,'variants':[]}
        for e in json.loads(self.matrix.read_text())['targets']:
            arch=e['architecture']
            abi={'elf_class':64,'endian':'little','elf_machine':'fixture','elf_flags':'0x0','interpreter':'/lib/ld-musl-fixture.so.1','libc':'musl','needed':['libssl.so.3'],'config_sha256':'a'*64,'toolchain_sha256':'b'*64,'openssl_abi_sha256':'c'*64,'rust_inputs_sha256':'d'*64}
            r={k:e[k] for k in ('architecture','sdk_sha256','firmware','target','subtarget','abi_family','libc','formats')}
            r.update(qualification='qualified',qualification_sha256='3'*64,build_id='4'*64,format_proofs={'apk':'5'*64,'ipk':'6'*64},abi=abi,abi_id=hashlib.sha256(json.dumps({'architecture':arch,'sdk_sha256':e['sdk_sha256'],'abi':abi},sort_keys=True,separators=(',',':')).encode()).hexdigest(),binaries={})
            for role in trial.NAMES:
                name=role+'-'+arch;f=self.assets/name;f.write_bytes(b'fixture '+name.encode());r['binaries'][role]={'name':name,'sha256':g.digest(f),'size':f.stat().st_size}
            self.manifest['variants'].append(r)
    def test_complete_metadata_fixture_and_partial_rejected(self):
        self.assertEqual(g.verify_manifest(self.manifest,self.matrix,self.assets),(35,105))
        data=copy.deepcopy(self.manifest);data['variants'].pop()
        with self.assertRaisesRegex(ValueError,'incomplete qualified'):g.verify_manifest(data,self.matrix,self.assets)
        data=copy.deepcopy(self.manifest);data['channel']='trial'
        with self.assertRaisesRegex(ValueError,'not a stable'):g.verify_manifest(data,self.matrix,self.assets)
    def test_changed_payload_wrong_qualification_duplicate_and_abi(self):
        data=copy.deepcopy(self.manifest);data['variants'][0]['qualification']='trial'
        with self.assertRaisesRegex(ValueError,'unqualified'):g.verify_manifest(data,self.matrix,self.assets)
        data=copy.deepcopy(self.manifest);data['variants'][0]['format_proofs'].pop('ipk')
        with self.assertRaisesRegex(ValueError,'per-format qualification'):g.verify_manifest(data,self.matrix,self.assets)
        data=copy.deepcopy(self.manifest);data['variants'][0]['abi']['endian']='big'
        with self.assertRaisesRegex(ValueError,'ABI identity'):g.verify_manifest(data,self.matrix,self.assets)
        data=copy.deepcopy(self.manifest);data['variants'][0]['binaries'].pop('sponsorblocktv-engine')
        with self.assertRaisesRegex(ValueError,'incomplete binary bundle'):g.verify_manifest(data,self.matrix,self.assets)
        data=copy.deepcopy(self.manifest);data['variants'].append(data['variants'][0])
        with self.assertRaisesRegex(ValueError,'duplicate ABI'):g.verify_manifest(data,self.matrix,self.assets)
        (self.assets/self.manifest['variants'][0]['binaries']['sponsorblocktv-engine']['name']).write_bytes(b'corrupt')
        with self.assertRaisesRegex(ValueError,'bad release payload'):g.verify_manifest(self.manifest,self.matrix,self.assets)
    def test_ephemeral_signature_wrong_key_and_duplicate_fields(self):
        private=self.root/'ephemeral-test.key';pub=self.root/'public.pem';data=self.root/'manifest';sig=self.root/'manifest.sig'
        subprocess.run(['openssl','genpkey','-algorithm','Ed25519','-out',str(private)],check=True,capture_output=True)
        subprocess.run(['openssl','pkey','-in',str(private),'-pubout','-out',str(pub)],check=True,capture_output=True)
        der=subprocess.run(['openssl','pkey','-pubin','-in',str(pub),'-outform','DER'],check=True,capture_output=True).stdout
        key=hashlib.sha256(der).hexdigest();data.write_bytes(b'{"fixture":true}')
        subprocess.run(['openssl','pkeyutl','-sign','-inkey',str(private),'-rawin','-in',str(data),'-out',str(sig)],check=True,capture_output=True)
        self.assertEqual(g.verify_signature(data,sig,pub,key),key)
        with self.assertRaisesRegex(ValueError,'untrusted signing key'):g.verify_signature(data,sig,pub,'f'*64)
        data.write_bytes(b'{"fixture":false}')
        with self.assertRaises(subprocess.CalledProcessError):g.verify_signature(data,sig,pub,key)
        with self.assertRaisesRegex(ValueError,'duplicate manifest'):g.strict_json(b'{"schema":1,"schema":2}')
    def test_source_and_matrix(self):
        self.assertEqual(trial.verify_origin(ROOT),'0.2.0')
        self.assertEqual(len(trial.inventory(ROOT)),35)
if __name__=='__main__':unittest.main()
