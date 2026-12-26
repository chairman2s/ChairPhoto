import json,os,re,subprocess,concurrent.futures as cf,html,urllib.parse,sys
D=os.environ['DEMOSAIC_WORK']+'/'
rows=json.load(open(D+'repo.json'))['data']
c={}
for r in rows:
    if 'publicdomain/zero' not in r[5]: continue
    try: mp=float(r[3])
    except: continue
    if mp<20: continue
    if re.search(r'Monochrom|Sigma|Phantom|Achromatic',' '.join(r[:2]),re.I): continue
    u=re.search(r"href='([^']+)'",r[7]).group(1); e=re.search(r"href='([^']+)'",r[8]);
    if not e: continue
    mb=re.search(r'\(([\d.]+)MB\)',r[7]); mb=float(mb.group(1)) if mb else 999
    if mb>150 or re.search(r'sraw|mraw|HE\b|high eff|pixel.?shift|HDR',r[2]+u,re.I): continue
    c.setdefault((r[0],r[1]),[]).append((mp,mb,u,e.group(1),r[2]))
print(len(c))
def ex(u):
    p=urllib.parse.quote(html.unescape(u),safe=':/%')
    t=subprocess.run(['curl','-s','-m','20',p],capture_output=True).stdout.decode('latin1')
    m=re.search(r'ISOSpeedRatings\s+(\d+)',t); return (int(m.group(1)) if m else None),t
jobs=[]
for k,v in c.items():
    v.sort(key=lambda a:(-a[0],a[1]))
    for x in v[:3]: jobs.append((k,x))
print(len(jobs))
with cf.ThreadPoolExecutor(6) as p: r=list(p.map(lambda j:ex(j[1][3])[0],jobs))
out=[dict(k=k,mp=x[0],mb=x[1],url=x[2],mode=x[4],iso=i) for (k,x),i in zip(jobs,r)]
json.dump(out,open(D+'cands.json','w'),indent=0)
import collections;print(collections.Counter(o['iso'] for o in out).most_common(20))
