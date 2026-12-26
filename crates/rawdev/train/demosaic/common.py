import numpy as np, ctypes, struct, json, os, sys, tempfile, rawpy
W=os.environ['DEMOSAIC_WORK']+'/'; T=W+'truth/'   # work folder: about 3 GB
BAY=np.array([[0,1],[1,2]],np.uint32)
XT=np.array([[1,1,0,1,1,2],[1,1,2,1,1,0],[2,0,1,0,2,1],[1,1,2,1,1,0],[1,1,0,1,1,2],[0,2,1,2,0,1]],np.uint32)
def load(n):
    a=np.load(T+n+'.npy'); m=json.load(open(T+n+'.json')); clip=(a==65535).all(-1)
    return a.astype(np.float32)/65535, np.array(m['M'],np.float32), clip
def mosaic(t,cfa):
    h,w=t.shape[:2]; s=cfa.shape[0]; yy,xx=np.mgrid[:h,:w]; return np.take_along_axis(t,cfa[yy%s,xx%s].astype(np.int64)[...,None],2)[...,0]
def write_dng(path,raw16,cfa,M):
    """Minimal DNG: white-balanced 16-bit mosaic, black 0, white 65535, D65 matrix from M (cam->sRGB), neutral 1."""
    h,w=raw16.shape
    xyz=np.array([[.412453,.357580,.180423],[.212671,.715160,.072169],[.019334,.119193,.950227]])
    cm=np.linalg.inv(np.asarray(M,float))@np.linalg.inv(xyz)
    ent=[];data=b''
    def add(tag,typ,vals):
        nonlocal data
        f={1:'B',3:'H',4:'I',5:'II',10:'ii',2:'s'}[typ]
        if typ==2: b=vals; n=len(vals)
        elif typ in(5,10): b=b''.join(struct.pack('<'+f,int(round(v*10000)),10000) for v in vals); n=len(vals)
        else: b=struct.pack('<%d%s'%(len(vals),f),*vals); n=len(vals)
        ent.append([tag,typ,n,b])
    s=cfa.shape[0]
    add(254,4,[0]);add(256,4,[w]);add(257,4,[h]);add(258,3,[16]);add(259,3,[1]);add(262,3,[32803]);add(271,2,b'Test\0');add(272,2,b'Truth\0')
    add(273,4,[0]);add(274,3,[1]);add(277,3,[1]);add(278,4,[h]);add(279,4,[w*h*2]);add(284,3,[1])
    add(33421,3,[s,s]);add(33422,1,[int(v) for v in cfa.ravel()])
    add(50706,1,[1,4,0,0]);add(50708,2,b'Test Truth\0');add(50711,3,[1]);add(50714,4,[0]);add(50717,4,[65535]);add(50721,10,cm.ravel());add(50728,5,[1,1,1]);add(50778,3,[21])
    ent.sort(); off=8+2+12*len(ent)+4; ex=b''; body=b''
    total=sum(len(e[3])+(len(e[3])&1) for e in ent if len(e[3])>4); raw_off=off+total
    for t,ty,n,b in ent:
        if t==273: b=struct.pack('<I',raw_off)
        if len(b)<=4: body+=struct.pack('<HHI',t,ty,n)+b.ljust(4,b'\0')
        else: body+=struct.pack('<HHII',t,ty,n,off+len(ex)); ex+=b+(b'\0' if len(b)&1 else b'')
    with open(path,'wb') as f: f.write(b'II*\0'+struct.pack('<I',8)+struct.pack('<H',len(ent))+body+struct.pack('<I',0)+ex+raw16.astype('<u2').tobytes())
ALG=dict(ahd=3,aahd=12,dcb=4,dht=11,ppg=2,vng=1)
def libraw(mos,cfa,M,alg):
    p=tempfile.mktemp(suffix='.dng'); write_dng(p,np.clip(np.round(mos*65535),0,65535),cfa,M)
    try:
        with rawpy.imread(p) as r:
            kw={} if alg=='markesteijn' else dict(demosaic_algorithm=rawpy.DemosaicAlgorithm(ALG[alg]))
            if alg=='markesteijn': kw=dict(demosaic_algorithm=rawpy.DemosaicAlgorithm.AHD)
            o=r.postprocess(**kw,user_wb=[1,1,1,1],output_color=rawpy.ColorSpace.raw,gamma=(1,1),no_auto_bright=True,no_auto_scale=False,output_bps=16,user_flip=0,adjust_maximum_thr=0.0,user_black=0,user_sat=65535)
    finally: os.remove(p)
    return o.astype(np.float32)/65535
_l=None
def rtp(mos,cfa,M,alg):
    global _l
    if _l is None: _l=ctypes.CDLL(os.path.dirname(os.path.abspath(__file__))+'/librtp.so')
    h,w=mos.shape; o=np.zeros((3,h,w),np.float32); i=np.ascontiguousarray(mos*65535,np.float32); c=np.ascontiguousarray(cfa,np.uint32); k=np.linalg.inv(M).astype(np.float32)  # rgb_cam below is cam->rgb
    k=np.ascontiguousarray(M,np.float32); P=lambda a:a.ctypes.data_as(ctypes.c_void_p)
    e=_l.rtp(alg.encode(),w,h,P(i),P(o),P(c),P(k)); assert e==0,e
    return np.moveaxis(o,0,-1)/65535
def srgb(x): x=np.clip(x,0,1); return np.where(x<=.0031308,12.92*x,1.055*x**(1/2.4)-.055)
def psnr(a,b,mask): return -10*np.log10(np.mean((a-b)[mask]**2))
def scores(o,t,M,clip):
    """linear camera dB, sRGB-gamma display dB (luma, chroma as Cb/Cr) away from borders and clipped pixels"""
    import cv2
    m=~(cv2.dilate(clip.astype(np.uint8),np.ones((13,13)))>0); m[:12]=m[-12:]=False; m[:,:12]=m[:,-12:]=False
    so,st=srgb(np.maximum(o,0)@M.T),srgb(t@M.T); d=so-st
    return dict(lin=psnr(o,t,m),srgb=psnr(so,st,m),chroma=-10*np.log10(np.mean(((d-d@np.array([.299,.587,.114],np.float32)[...,None])[m])**2)))
