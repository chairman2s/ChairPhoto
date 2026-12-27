"""burst_pairs.py DIR [v]: sums up what `burst_hidden .. pair` wrote into DIR (*.lo, *.hi). Hidden frames before and after the reference. Each alone, and their mean, in which a steady change cancels.
worse = more than 1 % of the hidden frame's noise power; sure = and 3 standard errors."""
import sys,glob,os,numpy as np
def rd(f):
    L=open(f).read().split('\n');return {tuple(map(int,l.split()[:2])):np.array(l.split(),float) for l in L if l and l[0]!='#'},L[0]
def load(tag,k=0):
    X={}
    for f in sorted(glob.glob(tag+'/*.lo')):
        (a,h),(b,_)=rd(f),rd(f[:-2]+'hi');q=[t for t in a if t in b]
        if q:X[os.path.basename(f)[:-3]]=(q,np.array([a[t] for t in q]),np.array([b[t] for t in q]),h)
    return X
def count(d,s):return ((d>.01).sum(),((d>.01)&(d>3*s)).sum(),(d<-.01).sum(),((d<-.01)&(d<-3*s)).sum())
if __name__=='__main__':
    X=load(sys.argv[1]);k=int(os.environ.get('K',0));T={n:np.zeros(4) for n in('before','after','mean')};N=0;per=[];G=[]
    for f,(q,A,B,h) in X.items():
        i,j=4+4*k,5+4*k;d=(A[:,i]+B[:,i])/2;s=np.hypot(A[:,j],B[:,j])/2
        c={'before':count(A[:,i],A[:,j]),'after':count(B[:,i],B[:,j]),'mean':count(d,s)}
        for n in T:T[n]+=c[n]
        N+=len(q);e=(A[:,3]+B[:,3])/2;G.append(-10*np.log10((e+d).mean()/e.mean()));per.append((c['mean'][1],c['mean'][0],c['before'][0],c['after'][0],c['mean'][2],len(q),G[-1],f,h[2:]))
    print(sys.argv[1],len(X),'bursts',N,'tiles, gain %.4f dB'%np.mean(G))
    for n in T:print('  %-6s worse %.2f%% sure %.2f%% | better %.1f%% sure %.1f%%'%(n,*(100*T[n]/N)))
    if len(sys.argv)>2:
        for p in sorted(per,reverse=True)[:14]:
            if p[1]+p[2]+p[3]:print('    mean: sure %3d worse %3d (before %3d after %3d) better %3d of %d gain %.3f %s %s'%p)
