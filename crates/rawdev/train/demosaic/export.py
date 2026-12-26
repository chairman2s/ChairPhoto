import os,sys,torch,numpy as np,struct,net as N
W=os.environ['DEMOSAIC_WORK']+'/'
q=torch.load(W+'ck_%s.pt'%sys.argv[1]); c=q['cfg']; s=q['sd']; assert c['kind']=='relu' and c['k3']==3; P=1 if q['cfa']=='bay' else 3
n=N.Net(N.BAY if P==1 else N.XT,**c); n.load_state_dict(s); wf,ws,wl=[t.detach() for t in n.weights()]
K=c.get('K',0); PP=P*P
if K: wm,wg,bg=n.wm.detach(),n.wg.detach(),s['gate.b']
else: wm,wg,bg=ws[:,:0],torch.zeros(PP,1,*wl.shape[2:]),torch.ones(PP,1)   # no extra windows: the gates' yardstick is unused
# a flat patch must stay exactly flat: take the net's answer to nothing off the last bias
with torch.no_grad(): z=n(torch.zeros(1,1,2*P*4+2*n.pad,2*P*4+2*n.pad))[0]
lb=s['last.b']-torch.stack([z[:,i//P,i%P] for i in range(P*P)]); print('answer to nothing',float(z.abs().max()))
f=open(os.path.dirname(os.path.abspath(__file__))+'/../../src/demosaic_%s.bin'%('bayer' if P==1 else 'xtrans'),'wb'); f.write(struct.pack('<6I',P,c['C'],c['D'],c['k1'],c['ks'],K))
w=lambda t:f.write(t.numpy().astype('<f4').tobytes())
w(wf);w(s['first.b'])
for i in range(c['D']): w(s['body.%d.weight'%i]);w(s['body.%d.bias'%i])
w(torch.cat([wl,wg],1));w(torch.cat([lb,bg],1));w(torch.cat([ws,wm],1)); print(f.tell())
