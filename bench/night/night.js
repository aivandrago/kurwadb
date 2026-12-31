// One night of an agent, written through the real engine. Texts and times of day are made up; answers, scores, hashes and timings are the engine's.
// KW=<the Node package> KURWA_MODEL=<potion-base-8M> node night.js <empty directory>   writes <directory>.log, a JSON line an event;
// docs/assets/demo-data.js is that log, shortened.
const {Store}=require(process.env.KW),fs=require('fs'),{spawnSync}=require('child_process');
const D=process.argv[2],PH=+process.argv[3]||0,L=D+'.log';
if(!PH){fs.rmSync(D,{recursive:true,force:true});fs.rmSync(L,{force:true});for(const p of [1,2]){const r=spawnSync(process.execPath,[__filename,D,p],{stdio:'inherit',env:process.env});console.log('phase',p,r.signal||r.status)}process.exit()}
let sd=PH*7919;const R=()=>{sd=(sd*1103515245+12345)&0x7fffffff;return sd/0x7fffffff},pick=a=>a[Math.floor(R()*a.length)];
const s=Store.open(D);s.loadEmbedder(process.env.KURWA_MODEL);
const out=o=>fs.appendFileSync(L,JSON.stringify(o)+'\n');
const T0=Date.UTC(2026,11,30,22),at=m=>T0+Math.round(m*60000);
const time=f=>{const a=process.hrtime.bigint(),v=f();return [v,Number(process.hrtime.bigint()-a)/1000]};
const svc=['web','payments','orders','search','mail','reports','login','images','billing','stock','chat','maps'];
const topic=t=>/backup|restore/i.test(t)?'backups':/release|deploy|roll/i.test(t)?'deploys':/disk|database|PostgreSQL|replica/i.test(t)?'databases':'services';
const rec=(id,text)=>({id,body:JSON.stringify({text}),fields:{topic:topic(text)},text,embed:true});
let id=1;
if(PH==1){
 const F=['Backups are kept for 30 days on the second server','A full restore takes about 20 minutes','Releases go out on Tuesday, never on a Friday','Rolling back a release is one command: deploy undo','The orders database runs PostgreSQL 16','Restarting payments drops open card sessions, so warn support first','The search index is rebuilt every night at 03:00','Certificates are renewed 30 days before they expire','Mail is sent through one queue; more than 500 waiting letters is a problem','Maya is on call this week','The reports job needs 8 GB of memory','Images are stored in two regions','Login locks an account after 10 wrong passwords','The web service answers from a cache for 60 seconds','The stock service reads from the replica, never from the main database','Billing closes the day at 00:30 and must not be restarted then','Old log files are deleted after 14 days','The main database fills about 3 GB of disk a day','Chat keeps connections open, so restart its servers one by one','Alerts at night go to the phone only when customers notice'];
 const tpl=[(x,i)=>`The ${x} service runs on ${2+i%5} servers`,(x,i)=>`${x} writes about ${3+i*2%17} MB of logs an hour`,(x,i)=>`The ${x} service needs ${1+i%4} GB of memory at rest`,(x,i)=>`A new version of ${x} starts in ${8+i*7%50} seconds`,(x,i)=>`The health check of ${x} is asked every ${5+i%6*5} seconds`,(x,i)=>`The ${x} team keeps its runbook in notes/${x}.md`];
 svc.forEach((x,i)=>tpl.forEach((t,j)=>F.push(t(x,i*3+j))));
 const n=['When %s answers slowly, look at the database first, then at the cache, and only then restart it. Write down what you found.','The last incident with %s took 40 minutes. The cause was a full disk on one server; the alert came too late.','To move %s to another server, copy its settings, start it there, wait for two green checks and stop the old one.','%s asks two other services on every request. When one of them is down it answers with older data for an hour.','A person signs off every change of the prices in %s. The agent may prepare the change and never applies it.'];
 const rows=F.map(t=>rec(id++,t));for(let k=0;k<960;k++)rows.push(rec(id++,n[k%5].replace('%s',svc[Math.floor(k/5)%12])+` Checked in week ${1+k%52}, note ${k+1}.`));
 s.put('facts',rows);
} else id=s.count('facts')+1;
// what the agent learns: [text, what it did about it]
const learn=PH==1?[['On the second server backups are kept for 30 days','same'],['The payments service must be restarted only after support is warned: open card sessions drop','same'],['The checkout page shows an error when payments is away for more than 5 seconds','new'],['The orders database runs PostgreSQL 17','replaces'],['Search answers slowly between 03:00 and 03:20 because its index is rebuilt','new'],['Backups are kept for 14 days on the second server','ask'],['A release is never made on a Friday','same'],['The images service returns old pictures for 10 minutes after a change','new'],['Maya is on call this week','same']]
 :[['The reports job needs 12 GB of memory','replaces'],['Mail: over 500 letters waiting in the queue is a problem','same'],['The main database fills about 3 GB a day','same'],['Two services write to the same disk on the reports server','new'],['A full restore takes about 35 minutes','ask'],['Chat servers are restarted one by one because connections stay open','same']];
const alerts=[['%s answers slowly','restart %s'],['The disk of %s is almost full','clean old logs of %s'],['%s failed its health check','restart %s'],['%s uses too much memory','restart %s'],['A certificate of %s expires soon','renew the certificate of %s'],['Letters of %s wait in the queue','start one more worker for %s'],['A new version of %s is waiting','deploy %s'],['The night backup of %s is late','run the backup of %s']];
const LIMIT=5000,[from,to,N]=PH==1?[4,311,46]:[314,476,30];let li=0,step=s.count('steps')||0;
const journal=(m,kind,data)=>({chain:'journal',row:{at:at(m),actor:'agent',kind,data:JSON.stringify(data)}});
const lastRow=()=>s.chainRead('journal',s.chainLast('journal').seq,1)[0];
const doStep=(m,n,name)=>{const [r,us]=time(()=>s.txn([{put:'steps',record:{id:n,body:JSON.stringify({name,state:'done'})}},{counter:{name:'spend:night',delta:1,limit:1e6}},journal(m,'step.done',{step:n,name})],[{coll:'steps',id:n,absent:true}]));return [r.ok,us]};
if(PH==2){ // the last step of the killed process: is it done?
 const last=JSON.parse(s.get('steps',step).body);const [ok,us]=doStep(312.6,step,last.name);out({m:312.6,t:'restart',rows:s.chainVerify('journal').rows,ok:s.chainVerify('journal').ok,spent:s.counterGet('spend:night')});out({m:312.8,t:'step',n:step,name:last.name,ok,us});
 if(ok)throw Error('the step ran twice');
}
for(let i=0;i<N;i++){
 let m=from+(to-from)*(i+R()*.7)/N;const x=pick(svc),[a,b]=pick(alerts),q=a.replace('%s',x),act=b.replace('%s',x);
 {const [h,us]=time(()=>s.search('facts',{text:q,embed:true,k:5}));out({m,t:'search',q,us,top:JSON.parse(s.get('facts',h[0].id).body).text})}
 const cents=30+Math.floor(R()*75)+(i%9==4?90:0);m+=.3;
 const [c,us]=time(()=>s.counterAdd([{name:'spend:night',delta:cents,limit:LIMIT}]));const total=s.counterGet('spend:night');out({m,t:'spend',cents,ok:c.ok,total,us});
 const j=time(()=>s.txn([journal(m,c.ok?'model.call':'model.refused',{about:q,cents})]));out({m,t:'row',row:lastRow(),us:j[1]});
 if(!c.ok)continue;
 if(i%5==2&&li<learn.length){m+=.4;const [text,did]=learn[li++];const [near,us]=time(()=>s.alike('facts',{text,k:3,min:.25}));const close=near.map(z=>[JSON.parse(s.get('facts',z.id).body).text,+z.score.toFixed(3)]);
  if(did=='new'||did=='ask'||did=='replaces')s.put('facts',rec(id++,text));out({m,t:'learn',text,did,close,us});s.txn([journal(m,'fact.'+(did=='same'?'known':did=='ask'?'question':did),{text})]);out({m,t:'row',row:lastRow()})}
 m+=.4;const name=PH==1&&i==N-1?'restart payments':act;const [ok,us2]=doStep(m,++step,name);out({m,t:'step',n:step,name,ok,us:us2});out({m,t:'row',row:lastRow()});
 if(PH==1&&i==N-1){out({m:m+.05,t:'killed'});process.kill(process.pid,'SIGKILL');while(1);}
}
// the prompt, for three budgets
const packs=[40,90,180].map(budget=>{const [p,us]=time(()=>s.pack({text:'payments answers slowly, can I restart it?',budget,must:[],sources:[{coll:'facts',text:true}]}));return {budget,tokens:p.tokens,dups:p.dups.length,dropped:p.dropped,hash:p.hash,us,items:p.items.map(z=>[JSON.parse(s.get('facts',z.id).body).text,z.tokens])}});
const st=s.stats();out({t:'end',packs,verify:s.chainVerify('journal'),facts:s.count('facts'),spent:s.counterGet('spend:night'),stats:{wal:st.walBytes,vectors:st.vectors},rss:Math.round(process.memoryUsage().rss/1e6)});s.close();
