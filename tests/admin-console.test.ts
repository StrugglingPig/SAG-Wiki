// @vitest-environment happy-dom
import {afterEach,beforeEach,expect,it,vi} from 'vitest';
import {mount,unmount,tick} from 'svelte';
import AdminApp from '../src/AdminApp.svelte';
import {setLanguage} from '../src/lib/i18n';

// The real dialog relies on a portal and transitions that need a browser, so the
// fixture renders the same children without them.
vi.mock('../src/components/ui/Modal.svelte',async()=>({default:(await import('./fixtures/ModalStub.svelte')).default}));

let app:ReturnType<typeof mount>;
let calls:{url:string;method:string;body:any}[]=[];
let teams:any[]=[];
let keys:any[]=[];
let audit:any[]=[];
let failures:Record<string,string>={};

const team={id:'team-1',name:'研发知识库',root:'/srv/teams/team-1',status:'active',created_at:1,updated_at:1,key_count:1,document_count:0};
const key={id:'key-1',team_id:'team-1',name:'codex-ingest',prefix:'sagt_abcd…wxyz',permissions:{read:true,write:true,delete:true},status:'active',created_at:1,last_used_at:null};

beforeEach(()=>{
 setLanguage('zh-CN');
 calls=[];teams=[team];keys=[key];audit=[];failures={};
 sessionStorage.clear();
 sessionStorage.setItem('sag.admin.token','session-token');
 globalThis.fetch=vi.fn(async (input:any,init:any)=>{
  const url=String(input);
  const method=init?.method??'GET';
  const body=init?.body?JSON.parse(init.body):undefined;
  calls.push({url,method,body});
  const fail=()=>failures[url.split('?')[0]];
  if(url.includes('/admin/session')&&method==='GET'){
   return new Response(JSON.stringify({configured:true}),{status:200});
  }
  if(url.includes('/admin/session')&&method==='POST'){
   if(body?.password!=='secret')return new Response(JSON.stringify({error:{message:'未授权'}}),{status:401});
   return new Response(JSON.stringify({token:'session-token',expires_at:1}),{status:200});
  }
  if(url.includes('/admin/api/status'))return new Response(JSON.stringify({admin_password_configured:true,api:{local_url:'http://127.0.0.1:24681'},theme:'light'}),{status:200});
  if(url.includes('/admin/api/teams')&&url.includes('/keys')&&method==='POST'){
   const created={...key,id:'key-2',name:body?.name,prefix:'sagt_new…1234'};
   if(fail())return new Response(JSON.stringify({error:{message:fail()}}),{status:400});
   keys=[...keys,created];
   return new Response(JSON.stringify({...created,key:'sagt_plaintext_secret'}),{status:200});
  }
  if(url.includes('/admin/api/teams')&&method==='POST'){
   const created={...team,id:'team-2',name:body?.name};
   if(fail())return new Response(JSON.stringify({error:{message:fail()}}),{status:400});
   teams=[...teams,created];
   return new Response(JSON.stringify(created),{status:200});
  }
  if(url.includes('/admin/api/teams')&&url.includes('/keys')){
   const id=url.split('/keys/')[1];
   if(method==='DELETE'){
    keys=keys.map(entry=>entry.id===id?{...entry,status:'deleted'}:entry);
    return new Response(JSON.stringify({id}),{status:200});
   }
   return new Response(JSON.stringify({keys}),{status:200});
  }
  if(url.includes('/admin/api/teams'))return new Response(JSON.stringify({teams}),{status:200});
  if(url.includes('/admin/api/audit'))return new Response(JSON.stringify({entries:audit}),{status:200});
  return new Response('{}',{status:200});
 }) as any;
 app=mount(AdminApp,{target:document.body});
});
afterEach(()=>{unmount(app);vi.restoreAllMocks();});

const text=()=>document.body.textContent??'';
/** The console loads its data asynchronously, so wait for the first render. */
async function ready(){
 await vi.waitFor(()=>expect(document.querySelector('.row-select')).toBeTruthy());
 // The page follows the browser language on mount; pin it for the assertions.
 setLanguage('zh-CN');
 await tick();
}
const button=(name:string)=>Array.from(document.querySelectorAll('button')).find(node=>node.textContent?.trim()===name) as HTMLButtonElement|undefined;

it('renders the team as a toggle button and keeps the selection in the address',async()=>{
 await ready();
 const select=document.querySelector('.row-select') as HTMLButtonElement;
 expect(select).toBeTruthy();
 expect(select.getAttribute('aria-pressed')).toBe('true');
 expect(location.search).toContain('team=team-1');
 select.click();
 await tick();
 expect(location.search).toContain('team=team-1');
});

it('asks before deleting a key and keeps the key when the dialog is cancelled',async()=>{
 await ready();
 button('删除')?.click();
 await tick();
 expect(text()).toContain('删除后此 Key 立即失效');
 expect(calls.some(call=>call.method==='DELETE')).toBe(false);
 button('取消')?.click();
 await tick();
 expect(calls.some(call=>call.method==='DELETE')).toBe(false);
});

it('deletes a key only after the confirmation',async()=>{
 await ready();
 button('删除')?.click();
 await tick();
 button('确认删除')?.click();
 await tick();
 expect(calls.some(call=>call.method==='DELETE')).toBe(true);
});

it('keeps the one time key on screen until it is acknowledged',async()=>{
 await ready();
 const input=document.querySelector('#key-name') as HTMLInputElement;
 input.value='new-agent';
 input.dispatchEvent(new Event('input',{bubbles:true}));
 await tick();
 button('创建 Key')?.click();
 await vi.waitFor(()=>expect(text()).toContain('sagt_plaintext_secret'));
 expect(text()).toContain('我已保存');
 button('我已保存')?.click();
 await tick();
 expect(text()).not.toContain('sagt_plaintext_secret');
});

it('shows a failed create next to the field and moves focus to it',async()=>{
 failures['/admin/api/teams']='Team 名称需为 1–100 个字符';
 await ready();
 const input=document.querySelector('#team-name') as HTMLInputElement;
 input.value='x'.repeat(120);
 input.dispatchEvent(new Event('input',{bubbles:true}));
 await tick();
 button('创建 Team')?.click();
 await vi.waitFor(()=>expect(document.querySelector('.error[role=alert]')).toBeTruthy());
 const error=document.querySelector('.error[role=alert]');
 expect(error?.textContent).toContain('Team 名称需为 1–100 个字符');
 expect(document.activeElement).toBe(error);
});

it('labels the name fields and offers a skip link',async()=>{
 await ready();
 expect(document.querySelector('label[for=team-name]')?.textContent).toBe('Team 名称');
 expect(document.querySelector('label[for=key-name]')?.textContent).toBe('Key 名称');
 expect(document.querySelector('a.skip')?.getAttribute('href')).toBe('#admin-main');
});
