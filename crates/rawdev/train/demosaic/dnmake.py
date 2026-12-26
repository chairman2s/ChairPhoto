# What the demosaic really receives: truth pictures -> sensor noise -> the engine's own denoiser. dnmake.py SPLIT CFA PER_PICTURE [WEIGHTS]
from common import *; import subprocess
def write_mosaic(path,data,cfa,wb,M):   # the engine's dump format
    with open(path,'wb') as f:
        f.write(b'CPM1'+struct.pack('<3I',data.shape[1],data.shape[0],len(cfa))+cfa.astype('<u4').tobytes()+wb.astype('<f4').tobytes()+M.astype('<f4').tobytes()+struct.pack('<fI',100,1)+b't'+data.astype('<f4').tobytes())
split,cf,per=sys.argv[1],sys.argv[2],int(sys.argv[3]); W=sys.argv[4:]; cfa=BAY if cf=='bay' else XT; Z=516
X=W+'tmp/dn%s'%cf; B=os.environ['DENOISE_BIN']   # cargo build --release --example denoise; rng=np.random.default_rng(11 if split=='train' else 12); ms=[];ts=[];info=[]
for nm in json.load(open(W+'split.json'))[split]:
    t,M,c=load(nm); s=min(16,.9/np.percentile(t[~c],99.8)); t=np.minimum(t*s,1); H,w=c.shape
    wb=np.array(json.load(open(T+nm+'.json'))['wb'],np.float32); wb=np.clip(wb,1.2 if wb[0]>1 else .8,3); wb[1]=1
    for _ in range(per):
        for tr in range(30):
            y,x=rng.integers(0,H-Z+1),rng.integers(0,w-Z+1)
            if c[y:y+Z,x:x+Z].mean()<.002: break
        else: continue
        e=min(1.2,np.exp(rng.normal(-.9,.6))); q=t[y:y+Z,x:x+Z]*e; g=10**rng.uniform(-4,-2); r=g*rng.uniform(1,4)
        m=mosaic(q/wb,cfa); m=np.minimum(m+rng.standard_normal(m.shape)*np.sqrt(g*m+r*r),1).astype(np.float32)
        write_mosaic(X+'.cpm',m,cfa,wb,M)
        subprocess.run([B,X+'.cpm',X+'o.cpm','1',*W],check=True,capture_output=True,env=dict(RAYON_NUM_THREADS='1'))
        o=np.frombuffer(open(X+'o.cpm','rb').read()[-4*Z*Z:],np.float32).reshape(Z,Z)*mosaic(np.broadcast_to(wb,q.shape),cfa)
        ms.append(o.astype(np.float16)); ts.append(q.astype(np.float16)); info.append((nm,float(g),float(e),float(np.sqrt(np.mean((np.sqrt(np.maximum(o,0))-np.sqrt(mosaic(q,cfa)))**2)))))
    print(nm,info[-1][1:],flush=True)
np.save(W+'dn_%s_%s_m.npy'%(split,cf),np.stack(ms)); np.save(W+'dn_%s_%s_t.npy'%(split,cf),np.stack(ts)); json.dump(info,open(W+'dn_%s_%s.json'%(split,cf),'w'))
