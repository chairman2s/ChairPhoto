# Download CC0 low-ISO RAWs from raw.pixls.us, demosaic with LibRaw, area-average >=3-4x, keep only the truth picture.
import json,re,subprocess,html,urllib.parse,sys,os,numpy as np,rawpy
D=os.environ['DEMOSAIC_WORK']+'/'
c=json.load(open(D+'cands.json')); g={}
for x in c:
    if x['iso'] and (x['iso']<=200 or (x['iso']<=400 and x['mp']>=40)):
        k=tuple(x['k'])
        if k not in g or x['mb']<g[k]['mb']: g[k]=x
bad=r'NIR|Pixel|Galaxy|E-M1MarkII|E-M5 Mark I|OM-1 Mark|OM-3|HUAWEI|QooCam|S200EXR|MADV|GoPro|7 II|PowerShot|Anafi|COOLPIX|Adobe|IQ180|EOS M6$|EOS M50|EOS M100|EOS 500D|EOS 550D|ILCE-7CM2|ILCE-7CR|DMC-G1|DMC-GH[12]'
v=[x for k,x in g.items() if not re.search(bad,' '.join(k))]
big=[x for x in v if x['mp']>=36]; small=sorted([x for x in v if 23<x['mp']<36],key=lambda x:' '.join(x['k']))
small=small[::2]
jobs=sorted(big+small,key=lambda x:(-(x['mp']>=36),x['url']))
def conv(p,out,mp):
    with rawpy.imread(p) as r:
        if r.color_desc!=b'RGBG' : return 'desc'
        k=r.rgb_xyz_matrix[:3].astype(float)
        xyz=np.array([[.412453,.357580,.180423],[.212671,.715160,.072169],[.019334,.119193,.950227]])
        cr=k@xyz; cr/=cr.sum(1,keepdims=True); M=np.linalg.inv(cr)
        wb=np.array(r.camera_whitebalance[:3]);
        if not (wb>0).all(): return 'wb'
        xt=r.raw_pattern is not None and r.raw_pattern.shape[0]==6
        a=r.postprocess(demosaic_algorithm=rawpy.DemosaicAlgorithm.AHD if not xt else None,use_camera_wb=True,output_color=rawpy.ColorSpace.raw,gamma=(1,1),no_auto_bright=True,output_bps=16,user_flip=0)
    f=4 if mp>=36 else 3
    a=a[8:-8,8:-8]; h,w=a.shape[0]//f*f,a.shape[1]//f*f; a=a[:h,:w].astype(np.float32)
    clip=(a>=64000).reshape(h//f,f,w//f,f,3).any((1,3,4))
    t=a.reshape(h//f,f,w//f,f,3).mean((1,3))
    # clipped pixels are marked by 65535 in all channels
    t=np.round(np.minimum(t,65534)).astype(np.uint16); t[clip]=65535
    np.save(out+'.npy',t); json.dump(dict(M=M.tolist(),wb=(wb/wb[1]).tolist(),f=f,clip=float(clip.mean())),open(out+'.json','w'))
    return f'{t.shape} clip {clip.mean():.4f}'
src=open(D+'SOURCES.md','a')
if src.tell()==0: src.write('# Truth pictures for the demosaic: raw.pixls.us, licence CC0 1.0 (public domain). Converted by fetch.py; the RAWs are not kept.\n')
S,N=int(sys.argv[1]),int(sys.argv[2])
print(len(jobs),sum(x['mb'] for x in jobs))
for x in jobs[S::N]:
    n=re.sub(r'\W+','_',' '.join(x['k'])); out=D+'truth/'+n
    if os.path.exists(out+'.json'): continue
    u=urllib.parse.quote(html.unescape(x['url']),safe=':/%'); p=D+'tmp/'+n+'.raw'
    subprocess.run(['curl','-s','-m','400','-o',p,u])
    try: msg=conv(p,out,x['mp'])
    except Exception as e: msg='ERR '+repr(e)[:200]
    print(n,x['iso'],msg,flush=True)
    src.write(f"- {n}: ISO {x['iso']}, {x['mp']} MP, <{u}> → {msg}\n"); src.flush()
    if os.path.exists(p): os.remove(p)
