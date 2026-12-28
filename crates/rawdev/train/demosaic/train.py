import sys,time,json,torch,torch.nn.functional as F,numpy as np,os
from net import *
W=os.environ['DEMOSAIC_WORK']+'/'
import argparse; A=argparse.ArgumentParser(); a=A.add_argument
a('name');a('--cfa',default='bay');a('--C',type=int,default=16);a('--D',type=int,default=3);a('--k1',type=int,default=6);a('--ks',type=int,default=10);a('--k3',type=int,default=3);a('--kind',default='relu');a('--steps',type=int,default=20000);a('--bs',type=int,default=24);a('--lr',type=float,default=2e-3);a('--init',default='');a('--th',type=int,default=1);a('--noise',type=float,default=.35);a('--seed',type=int,default=0);a('--crop',type=int,default=48);a('--ch',type=float,default=.5);a('--K',type=int,default=0);a('--dn',type=float,default=0.);a('--stop',type=int,default=0);a('--db',type=float,default=0.)
A=A.parse_args(); torch.set_num_threads(A.th); torch.manual_seed(A.seed); rng=np.random.default_rng(A.seed)
cfa=BAY if A.cfa=='bay' else XT; net=Net(cfa,A.C,A.D,A.k1,A.ks,A.kind,A.k3,True,A.K)
if A.init:
    # a deeper net may start from a shallower one: the new residual layers start as almost nothing
    sd=torch.load(A.init)['sd']; cut=lambda v,k:v[...,(v.shape[-1]-k)//2:,(v.shape[-1]-k)//2:][...,:k,:k]
    for n_ in ('skip.w','mix.w'):
        if n_ in sd: sd[n_]=cut(sd[n_],A.ks).clone()
    if 'gate.w' in sd and sd['gate.w'].shape[1]<A.K+1:
        o=sd['gate.w'].shape[1]-1; new=net.state_dict()
        for n_ in('gate.w','gate.b'): v=new[n_].clone(); v[:,:o]=sd[n_][:,:o]; v[:,-1]=sd[n_][:,-1]; sd[n_]=v
        v=new['mix.w'].clone(); v[:,:8*o]=sd['mix.w']; sd['mix.w']=v
    miss=net.load_state_dict(sd,strict=False)[0]; print('grown',miss)
    with torch.no_grad():
        for n_ in miss:
            if 'body' in n_: net.get_parameter(n_).mul_(.05)
D=np.load(W+'patches.npy',mmap_mode='r'); N=len(D); s=cfa.shape[0]; c=A.crop; full_=c+2*net.pad; assert full_<=106,full_
opt=torch.optim.Adam(net.parameters(),A.lr,betas=(.9,.99)); print(A.name,'MAC/px',net.macs,'pad',net.pad,flush=True)
def blur(x,sig):
    g=torch.exp(-torch.arange(-2,3.)**2/(2*sig*sig)); g=g/g.sum(); k=(g[:,None]*g[None])[None,None].expand(3,1,5,5); return F.conv2d(F.pad(x,(2,2,2,2),mode='reflect'),k,groups=3)
def batch():
    i=np.sort(rng.integers(0,N,A.bs)); y,x=rng.integers(0,113-full_,2); t=torch.from_numpy(D[i][:,y:y+full_,x:x+full_].astype(np.float32)/32768).permute(0,3,1,2)
    if rng.random()<.5: t=t.flip(2)
    if rng.random()<.5: t=t.flip(3)
    if rng.random()<.5: t=t.transpose(2,3)
    if rng.random()<.3: t=blur(t,rng.uniform(.3,.7))
    if rng.random()<.15:   # small lateral colour shift, as real lenses leave
        for ch in(0,2):
            d=rng.uniform(-.5,.5,2); q=torch.tensor([[[1,0,2*d[0]/full_],[0,1,2*d[1]/full_]]],dtype=torch.float32).expand(A.bs,-1,-1); t[:,ch:ch+1]=F.grid_sample(t[:,ch:ch+1],F.affine_grid(q,(A.bs,1,full_,full_),align_corners=False),mode='bicubic',padding_mode='reflection',align_corners=False)
        t=t.clamp_min(0)
    g=torch.from_numpy(np.exp(rng.normal(0,.5,(A.bs,1,1,1))-.2)*np.exp(rng.normal(0,.15,(A.bs,3,1,1)))).float(); t=t*g
    m=t.gather(1,tl(cfa,full_,full_)[None,None].expand(A.bs,1,-1,-1))
    # shot + read noise, exposure 1 = white; half the batch near clean
    k=torch.from_numpy(np.where(rng.random((A.bs,1,1,1))<A.noise,10**rng.uniform(-4.5,-2.5,(A.bs,1,1,1)),10**rng.uniform(-6,-4.5,(A.bs,1,1,1)))).float(); rd=k*torch.from_numpy(rng.uniform(.5,4,(A.bs,1,1,1))).float()
    m=m+torch.randn_like(m)*torch.sqrt(k*m.clamp_min(0)+rd*rd*1.0)
    return enc(m),enc(t),k
if A.dn:   # mosaics as the engine's denoiser leaves them, with their truth (dnmake.py)
    Dm,Dt=[np.load(W+'dn_train_%s_%s.npy'%(A.cfa,k),mmap_mode='r') for k in 'mt']; cf_=net.cfa
    def where(p):   # the first place in a turned pattern where the home pattern starts
        return next((y,x) for y in range(s) for x in range(s) if (np.roll(p,(-y,-x),(0,1))==cf_).all())
    TURN=[(a,b,c_) for a in(0,1) for b in(0,1) for c_ in(0,1)]
    def turn(v,k): v=v[::-1] if k[0] else v; v=v[:,::-1] if k[1] else v; return v.swapaxes(0,1) if k[2] else v
    Q=Dm.shape[1]; AT={k:where(turn(np.tile(cf_,(Q//s,Q//s)),k)[:s,:s]) for k in TURN}
def batch_dn():
    ms,ts=[],[]
    for _ in range(A.bs):
        i=rng.integers(len(Dm)); k=TURN[rng.integers(8)]; oy,ox=AT[k]; y,x=[o+s*int(rng.integers((Q-o-full_)//s+1)) for o in(oy,ox)]
        m,t=turn(Dm[i],k)[y:y+full_,x:x+full_].astype(np.float32),turn(Dt[i],k)[y:y+full_,x:x+full_].astype(np.float32); g=float(np.exp(rng.normal(0,.3))); ms.append(m*g); ts.append(t*g)
    return enc(torch.from_numpy(np.stack(ms))[:,None]),enc(torch.from_numpy(np.stack(ts)).permute(0,3,1,2)),torch.zeros(A.bs,1,1,1)
def linear_start():
    # least squares for the linear window, on what the constraint leaves free
    with torch.no_grad():
        P=net.P; ks=net.ks; c=(ks-2)//2; XX=torch.zeros(P*P,ks*ks,ks*ks); XY=torch.zeros(P*P,ks*ks,8); n=net.ms.sum((2,3))
        for _ in range(60):
            m,t,k=batch(); p=net.pad; tg=target8(t[:,:,p:-p,p:-p],cfa); u=F.unfold(m[:,:,p-c:m.shape[2]-p+c,p-c:m.shape[3]-p+c],ks,stride=2).reshape(len(m),ks*ks,c_//2,c_//2)
            for i in range(P*P):
                x=u[:,:,i//P::P,i%P::P].permute(0,2,3,1).reshape(-1,ks*ks); y=tg[:,:,i//P::P,i%P::P].permute(0,2,3,1).reshape(-1,8); M=net.ms[i].reshape(3,-1); a=x@M.T/n[i]
                x=x-a@M; y=y-a[:,net.tg[i]]; XX[i]+=x.T@x; XY[i]+=x.T@y
        for i in range(P*P): net.skip.w[i,:,0]=torch.linalg.solve(XX[i]+1e-4*XX[i].diagonal().mean()*torch.eye(ks*ks),XY[i]).T.reshape(8,ks,ks)
c_=A.crop
if not A.init: linear_start()
t0=time.time(); run_=0; ema={k:v.clone() for k,v in net.state_dict().items()}
CW=A.ch
for it in range(1,A.steps+1):
    for q in opt.param_groups: q['lr']=A.lr*min(1,it/300)*(.5*(1+math.cos(math.pi*it/A.steps))+.005)
    m,t,k=batch_dn() if A.dn and rng.random()<A.dn else batch(); o=net(m); p=net.pad; tg=target8(t[:,:,p:-p,p:-p],cfa); d=o-tg
    wt=1/(1+20*torch.sqrt(k))     # noisy samples carry less weight, clean detail decides
    l=(torch.sqrt(d*d+1e-6)*wt).mean()+10*((d*d)*wt).mean()
    if CW:                       # false colour: disagreement between the two rebuilt colours of a pixel
        e=torch.cat([d[:,2*i:2*i+1]-d[:,2*i+1:2*i+2] for i in range(4)],1); l=l+CW*(torch.sqrt(e*e+1e-6)*wt).mean()
    if A.db: l=l+A.db*torch.log((d*d).mean((1,2,3))+3e-6).mean()   # every patch's dB counts alike
    opt.zero_grad(set_to_none=True); l.backward(); torch.nn.utils.clip_grad_norm_(net.parameters(),1.); opt.step(); run_+=float(l.detach())
    with torch.no_grad():
        b=min(.999,it/(it+10.))
        for n,v in net.state_dict().items(): ema[n].lerp_(v,1-b)
    if it%1000==0: print(it,'loss %.5f'%(run_/1000),'%.0fs'%(time.time()-t0),flush=True); run_=0
    if it%2000==0 or it==A.steps: torch.save(dict(sd=ema,cfg=net.cfg,cfa=A.cfa),W+'ck_%s.pt'%A.name)
    if it==A.stop: break   # a short trial on the long run's schedule
