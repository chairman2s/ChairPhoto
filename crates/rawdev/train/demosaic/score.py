# score nets and baselines: ev.py tune|report  name...   (names: librtprocess/LibRaw algorithms or ck names)
from common import *; import torch; torch.set_num_threads(1); import net as N
sp=json.load(open(W+'split.json'))[sys.argv[1]]; noise=0
args=[a for a in sys.argv[2:] if not a.startswith('--')]
for a in sys.argv:
    if a.startswith('--noise='): noise=float(a[8:])
cache=W+'evcache.json'; C=json.load(open(cache)) if os.path.exists(cache) else {}
def truth(n):
    t,M,c=load(n); s=min(16,.9/np.percentile(t[~c],99.8)); t=np.minimum(t*s,1); h,w=t.shape[:2]; y,x=max(0,(h-1200)//2),max(0,(w-1600)//2); return t[y:y+1200,x:x+1600],M,c[y:y+1200,x:x+1600]
res={}
for a in args:
    net=None; ck=W+'ck_%s.pt'%a
    if os.path.exists(ck): q=torch.load(ck); cf=q['cfa']; net=N.Net(N.BAY if cf=='bay' else N.XT,**q['cfg']); net.load_state_dict(q['sd'])
    cfa=(XT if cf=='xt' else BAY) if net else (XT if a in('markesteijn','xt1','xt3') else BAY); r=[]
    for n in sp:
        key=f'{a}|{n}|{noise}'
        if net is None and key in C: r.append(C[key]); continue
        t,M,c=truth(n); m=mosaic(t,cfa)
        if noise: g=np.random.default_rng(5); m=m+g.standard_normal(m.shape,dtype=np.float32)*np.sqrt(noise*np.maximum(m,0)+(2*noise)**2)
        o=N.run(net,m) if net else (libraw if a in ALG or a=='markesteijn' else rtp)(m,cfa,M,a)
        v=[float(x) for x in scores(o,t,M,c).values()]; r.append(v)
        if net is None: C[key]=v; json.dump(C,open(cache,'w'))
    res[a]=r; print('%-14s lin %.2f srgb %.2f chroma %.2f | '%(a,*np.mean(r,0)),' '.join('%.1f'%x[1] for x in r),flush=True)
