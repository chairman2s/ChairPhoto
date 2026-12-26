# Patch store for training: split by camera, normalise brightness, take uniform and hard patches (linear u16, 112 px).
from common import *; import glob
names=sorted(os.path.basename(p)[:-4] for p in glob.glob(T+'*.npy') if os.path.exists(p[:-4]+'.json'))
drop=('EOS_M6','7CM2','7CR'); names=[n for n in names if not n.endswith(drop)]
rng=np.random.default_rng(1)
rep='Fujifilm_GFX_50R Fujifilm_X_T5 Hasselblad_X1D_II_50C Hasselblad_Hasselblad_H4D Leica_SL2 Leica_Q2 Nikon_D850 Nikon_D810 Pentax_K_1_Mark_II Phase_One_IQ3_100MP Phase_One_P45 Sony_ILCE_7R Sony_ILCE_7RM2 Sony_ILCA_99M2 Pentax_645Z Canon_EOS_5DS_R Phase_One_IQ150'.split()
tun='Fujifilm_GFX100S Fujifilm_GFX_50S Sony_DSC_RX1RM3 Hasselblad_H4D_50 Phase_One_P65_ Sony_ILCE_7RM4A Hasselblad_H6D_100c Fujifilm_X100VI'.split()
same='Pentax_645D Phase_One_IQ3_100MP_Trichr'.split()+sys.argv[1:]   # the same scenes as a report/tune file
assert all(n in names for n in rep+tun); trn=[n for n in names if n not in rep+tun+same]
json.dump(dict(report=rep,tune=tun,train=trn),open(W+'split.json','w'),indent=1)
P=112; out=[]
import cv2
for n in trn:
    a,M,c=load(n)
    s=min(16,.9/np.percentile(a[~c],99.8)); a=a*s; H,W=a.shape[:2]; y=np.sqrt(np.maximum(a,0)+1e-3)
    # difficulty: error of plain neighbour averaging of a mosaic, in the root domain
    m=mosaic(y,BAY); e=np.abs(cv2.blur(y,(2,2))-0); l=y@np.array([.3,.5,.2],np.float32); d=np.abs(cv2.Laplacian(l,cv2.CV_32F)); cd=np.abs(cv2.Laplacian(y[...,0]-y[...,1],cv2.CV_32F))+np.abs(cv2.Laplacian(y[...,2]-y[...,1],cv2.CV_32F)); D=cv2.blur(d+2*cd,(P,P)); bad=cv2.dilate(c.astype(np.uint8),np.ones((P+1,P+1)))
    ys=rng.integers(0,H-P,4000); xs=rng.integers(0,W-P,4000); ok=bad[ys+P//2,xs+P//2]==0; ys,xs=ys[ok],xs[ok]; w=D[ys+P//2,xs+P//2]**1.5
    if len(ys)<300: print('skip',n); continue
    k=np.concatenate([rng.choice(len(ys),60,replace=False),rng.choice(len(ys),180,replace=False,p=w/w.sum())])
    for i in np.unique(k): out.append(np.clip(np.round(a[ys[i]:ys[i]+P,xs[i]:xs[i]+P]*32768),0,65535).astype(np.uint16))
o=np.stack(out); np.save(W+'patches.npy',o); print(len(names),len(trn),o.shape,o.nbytes/1e9); print('report',rep,'tune',tun)
