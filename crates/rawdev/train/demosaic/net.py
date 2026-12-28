# Tiny demosaic net: a phase-aware strided first layer, a shared body at half resolution, a phase-aware last layer.
import torch,torch.nn as nn,torch.nn.functional as F,numpy as np,math
E0=4e-4
def enc(x): return x/torch.sqrt(x.abs()+E0)
def dec(y): y2=y*y; return torch.sign(y)*(y2+torch.sqrt(y2*y2+4*y2*E0))/2
BAY=np.array([[0,1],[1,2]])
XT=np.array([[1,1,0,1,1,2],[1,1,2,1,1,0],[2,0,1,0,2,1],[1,1,2,1,1,0],[1,1,0,1,1,2],[0,2,1,2,0,1]])
def tl(a,h,w): s=a.shape[0]; return torch.from_numpy(np.tile(a,(h//s+1,w//s+1)+(1,)*(a.ndim-2))[:h,:w].copy()).long()
OTH=np.array([[1,2],[0,2],[0,1]])
class Phased(nn.Module):
    """a conv with one weight set per phase of the output grid (P x P phases)"""
    def __init__(s,ci,co,k,stride,P,bias=True):
        super().__init__(); s.k,s.st,s.P=k,stride,P
        s.w=nn.Parameter(torch.randn(P*P,co,ci,k,k)*(1/(ci*k*k))**.5); s.b=nn.Parameter(torch.zeros(P*P,co)) if bias else None
    def forward(s,x,w=None):
        P,st,k=s.P,s.st,s.k; H,W=(x.shape[2]-k)//st+1,(x.shape[3]-k)//st+1
        if P==1: return F.conv2d(x,(s.w if w is None else w)[0],None if s.b is None else s.b[0],stride=st)
        out=None; rows=[]
        for p in range(P):
            cols=[]
            for q in range(P):
                i=p*P+q
                cols.append(F.conv2d(x[:,:,p*st:p*st+(H//P-1)*st*P+k,q*st:q*st+(W//P-1)*st*P+k],(s.w if w is None else w)[i],None if s.b is None else s.b[i],stride=st*P))
            rows.append(torch.stack(cols,-1).flatten(-2))
        return torch.stack(rows,-2).flatten(-3,-2) if False else torch.stack(rows,3).reshape(x.shape[0],-1,H,W)
class Net(nn.Module):
    def __init__(s,cfa,C=16,D=3,k1=6,ks=10,kind='relu',k3=3,dc=False,K=0):
        super().__init__(); s.cfa=cfa; s.kind=kind; s.dc=dc; P=cfa.shape[0]//2; s.P=P; s.cfg=dict(C=C,D=D,k1=k1,ks=ks,kind=kind,k3=k3,dc=dc,K=K); s.K=K
        s.k1,s.ks,s.k3=k1,ks,k3; g=2 if kind=='gate' else 1; s.r=2 if kind=='dw' else 1
        s.first=Phased(1,C*g,k1,2,P); s.skip=Phased(1,8,ks,2,P,False)
        with torch.no_grad(): s.skip.w.mul_(.01)
        if kind=='dw': s.body=nn.ModuleList(nn.ModuleList([nn.Conv2d(C,C,5,groups=C),nn.Conv2d(C,2*C,1),nn.Conv2d(C,C,1)]) for _ in range(D))
        else: s.body=nn.ModuleList(nn.Conv2d(C,C*g,3) for _ in range(D))
        s.last=Phased(C,8,k3,1,P)
        with torch.no_grad(): s.last.w.mul_(.1)
        if K:   # K more linear windows, mixed per quad by how the features compare, not by how strong they are
            assert dc; s.mix=Phased(1,8*K,ks,2,P,False); s.gate=Phased(C,K+1,3,1,P)
            with torch.no_grad(): s.mix.w.mul_(.1)
        body=sum(p.numel() for n,p in s.body.named_parameters() if 'weight' in n)
        s.macs=(k1*k1*C*g+ks*ks*8+body+k3*k3*C*8+(ks*ks*8*K+9*C*(K+1) if K else 0))/4
        s.hr=s.r*D+(k3-1)//2                       # quads of context the body eats on each side
        n=max(2*((s.hr+P-1)//P*P)+(k1-2)//2,(ks-2)//2); a=2*P; s.pad=(n+a-1)//a*a
        if dc:
            # every window tap's filter colour, per phase: filters are made blind to each colour's local mean
            def cols(k):
                c=(k-2)//2; n=cfa.shape[0]; o=np.zeros((P*P,k,k),int)
                for i in range(P*P):
                    for y in range(k):
                        for x in range(k): o[i,y,x]=cfa[(2*(i//P)-c+y)%n,(2*(i%P)-c+x)%n]
                return torch.nn.functional.one_hot(torch.from_numpy(o),3).float().permute(0,3,1,2)   # P*P,3,k,k
            s.register_buffer('m1',cols(k1),False); s.register_buffer('ms',cols(ks),False)
            tg=np.zeros((P*P,8),int); n=cfa.shape[0]
            for i in range(P*P):
                for q in range(4): tg[i,2*q:2*q+2]=OTH[cfa[(2*(i//P)+q//2)%n,(2*(i%P)+q%2)%n]]
            s.register_buffer('tg',torch.from_numpy(tg),False)
    G=10.
    def weights(s):
        """the constrained weights: first layer filters sum to 0 over each colour, the linear window to 1 over its own colour and 0 over the others"""
        if not s.dc: return s.first.w,s.skip.w,s.last.w
        def z(w,m): # w: PP,co,1,k,k ; m: PP,3,k,k
            n=m.sum((2,3)); a=torch.einsum('poyx,pcyx->poc',w[:,:,0],m)/n[:,None]; return w-torch.einsum('poc,pcyx->poyx',a,m)[:,:,None]
        sk=z(s.skip.w,s.ms); m=s.ms/s.ms.sum((2,3),keepdim=True); sk=sk+torch.stack([m[p][s.tg[p]] for p in range(len(m))])[:,:,None]
        if s.K: s.wm=z(s.mix.w,s.ms); s.wg=torch.cat([s.gate.w[:,:s.K],s.gate.w[:,s.K:].abs()],1)
        return z(s.first.w,s.m1)*s.G,sk,s.last.w/s.G
    def act(s,x):
        if s.kind=='gate': a,b=x.chunk(2,1); return a*F.relu(b)
        return F.relu(x)
    def forward(s,m):
        """m: B1HW encoded mosaic, origin at phase 0, with `pad` px of context all round (interior a multiple of the pattern)"""
        p=s.pad; H,W=m.shape[2]-2*p,m.shape[3]-2*p; P=s.P
        c=(s.ks-2)//2; wf,ws,wl=s.weights(); mw=m[:,:,p-c:p+H+c,p-c:p+W+c]; sk=s.skip(mw,ws)
        # when phased, compute whole pattern cells and cut
        e=(s.hr+P-1)//P*P; c=(s.k1-2)//2
        if p>=2*e+c: a=2*e
        else: a=2*s.hr; e=s.hr
        x=m[:,:,p-a-c:p+H+a+c,p-a-c:p+W+a+c]
        if P>1 and e%P:   # pad so the grid is whole cells
            raise RuntimeError('pad')
        x=s.act(s.first(x,wf)); k=e-s.hr
        if k: x=x[:,:,k:-k,k:-k]
        for b in s.body:
            if s.kind=='dw':
                u,v=b[1](b[0](x)).chunk(2,1); x=x[:,:,2:-2,2:-2]+b[2](u*F.relu(v))
            else: x=s.act(b(x))+x[:,:,1:-1,1:-1]
        if s.K:
            g=s.gate(x,s.wg); g=g[:,:s.K]/(g[:,s.K:].abs()+.05); v=s.mix(mw,s.wm); sk=sk+(v.reshape(len(v),s.K,8,*v.shape[2:])*g[:,:,None]).sum(1)
        return sk+s.last(x,wl)
def target8(t,cfa):
    B,_,H,W=t.shape; o=tl(OTH[cfa],H,W).permute(2,0,1); g=torch.gather(t,1,o[None].expand(B,-1,-1,-1))
    return torch.cat([g[:,:,y::2,x::2] for y in(0,1) for x in(0,1)],1)
def full(out8,m,cfa):
    B,_,h,w=out8.shape; H,W=2*h,2*w; g=out8.new_zeros(B,2,H,W); i=0
    for y in(0,1):
        for x in(0,1): g[:,:,y::2,x::2]=out8[:,2*i:2*i+2]; i+=1
    o=tl(OTH[cfa],H,W).permute(2,0,1); r=out8.new_zeros(B,3,H,W)
    r=r.scatter(1,o[None].expand(B,-1,-1,-1),g); return r.scatter(1,tl(cfa,H,W)[None,None].expand(B,-1,-1,-1),m)
def mirror(n,lo,hi,s):
    """indices lo..hi of an n-long axis, mirrored about a symmetry line of the pattern (Bayer: any; X-Trans: 2 mod 3)"""
    a,b=(0,n-1) if s==2 else (2,(n-3)//3*3+2); i=np.arange(lo,hi)
    for _ in range(8): i=np.where(i<0,2*a-i,i); i=np.where(i>=n,2*b-i,i)
    return i
def run(net,mos,T=384):
    """numpy linear WB mosaic -> linear RGB"""
    p=net.pad; s=net.cfa.shape[0]; H,W=mos.shape; HH,WW=(-H)%s+H,(-W)%s+W
    m=enc(torch.from_numpy(mos[mirror(H,-p,HH+p,s)][:,mirror(W,-p,WW+p,s)].astype(np.float32)))[None,None]; out=np.zeros((HH,WW,3),np.float32); T=T//s*s
    with torch.no_grad():
        for y in range(0,HH,T):
            for x in range(0,WW,T):
                h,w=min(T,HH-y),min(T,WW-x); a=m[:,:,y:y+h+2*p,x:x+w+2*p]
                out[y:y+h,x:x+w]=dec(full(net(a),a[:,:,p:p+h,p:p+w],net.cfa))[0].permute(1,2,0).numpy()
    return out[:H,:W]
if __name__=='__main__':
    for cfa in(BAY,XT):
        for k in('relu','gate','dw'):
            n=Net(cfa,kind=k); m=torch.randn(2,1,48+2*n.pad,48+2*n.pad); o=n(m); print(k,n.pad,n.macs,o.shape)
            # phase check: a shift by one pattern cell must shift the answer
            s=cfa.shape[0]; b=torch.randn(1,1,96+2*n.pad,96+2*n.pad); A=n(b); B=n(b[:,:,s:,s:-s] if 0 else b[:,:,s:s+48+2*n.pad,s:s+48+2*n.pad]); print(float((A[:,:,s//2:s//2+24,s//2:s//2+24]-B).abs().max()))
            c=torch.zeros(1,1,96+2*n.pad,96+2*n.pad)
    assert all(XT[i%6,j%6]==XT[mirror(60,-9,69,6)[i+9-0]%6 if 0 else i%6,j%6] for i in range(6) for j in range(6))
    for n in(60,61,62,64,65):
        i=mirror(n,-20,n+20,6); q=np.arange(-20,n+20); assert (XT[i%6]==XT[q%6]).all() and (XT[:,i%6]==XT[:,q%6]).all()
