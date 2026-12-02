<script lang="ts">
 import {onMount} from 'svelte';
 import {t,setLanguage,resolveBrowserLanguage} from './lib/i18n';
 import {logo} from './lib/icons';
 import * as api from './lib/admin-connection';

 type Team=api.AdminTeam;
 type Key=api.AdminKey;

 let configured=true,token=api.adminToken(),busy=false,error='',notice='',password='';
 let teams:Team[]=[],selected='',keys:Key[]=[],audit:any[]=[];
 let teamName='',keyName='',read=true,write=false,remove=false;
 let createdKey='',mcpConfig='',mcpUrl='';
 let apiStatus:any=null;

 const selectedTeam=()=>teams.find(team=>team.id===selected);

 async function refresh(){
  error='';
  try{
   const [teamList,status]=await Promise.all([api.adminTeams(),api.adminStatus()]);
   teams=teamList.teams;
   apiStatus=status.api;
   if(!selected&&teams.length)selected=teams[0].id;
   if(selected)await loadKeys();
   audit=(await api.adminAudit()).entries;
  }catch(e){error=e instanceof Error?e.message:String(e);}
 }
 async function loadKeys(){
  if(!selected){keys=[];return;}
  try{keys=(await api.adminKeys(selected)).keys;}catch(e){error=e instanceof Error?e.message:String(e);}
 }
 async function login(password:string){
  busy=true;error='';
  try{
   const session=await api.adminLogin(password);
   api.setAdminToken(session.token);
   token=session.token;
   await refresh();
  }catch(e){error=e instanceof Error?e.message:String(e);}
  finally{busy=false;}
 }
 async function signOut(){
  try{await api.adminLogout();}catch{/* the session is dropped locally anyway */}
  api.setAdminToken('');
  token='';
  teams=[];keys=[];audit=[];
 }
 async function createTeam(){
  busy=true;error='';notice='';
  try{
   const team=await api.adminCreateTeam(teamName.trim());
   teamName='';
   selected=team.id;
   await refresh();
   notice=$t('Team 已创建');
  }catch(e){error=e instanceof Error?e.message:String(e);}
  finally{busy=false;}
 }
 async function createKey(){
  busy=true;error='';notice='';createdKey='';mcpConfig='';
  try{
   const result=await api.adminCreateKey(selected,keyName.trim(),{read,write,delete:remove});
   keyName='';
   createdKey=result.key;
   const url=`${apiStatus?.local_url??''}/mcp`;
   mcpUrl=url;
   mcpConfig=JSON.stringify({mcpServers:{'sag-wiki':{type:'http',url,headers:{Authorization:`Bearer ${result.key}`}}}},null,2);
   await loadKeys();
   notice=$t('Key 已创建，请立即复制并妥善保管');
  }catch(e){error=e instanceof Error?e.message:String(e);}
  finally{busy=false;}
 }
 async function setStatus(key:Key,status:'active'|'disabled'){
  error='';
  try{await api.adminSetKeyStatus(selected,key.id,status);await loadKeys();}catch(e){error=e instanceof Error?e.message:String(e);}
 }
 async function revoke(key:Key){
  error='';
  try{await api.adminRevokeKey(selected,key.id);await loadKeys();}catch(e){error=e instanceof Error?e.message:String(e);}
 }
 async function copy(text:string){
  try{await navigator.clipboard.writeText(text);notice=$t('已复制');}catch{notice=$t('复制失败，请手动选择');}
 }
 function formatTime(value?:number|null){
  if(!value)return $t('从未');
  return new Date(value).toLocaleString();
 }
 onMount(async()=>{
  setLanguage(resolveBrowserLanguage(navigator.language));
  try{configured=(await api.adminBootstrap()).configured;}catch{configured=true;}
  if(token)await refresh();
 });
</script>

<main class="admin">
 <header>
  <div class="brand">{@html logo}<h1>SAG Wiki · {$t('团队管理后台')}</h1></div>
  {#if token}<button class="outline" onclick={signOut}>{$t('退出')}</button>{/if}
 </header>

 {#if !token}
  <section class="panel login">
   <h2>{$t('管理员登录')}</h2>
   {#if !configured}
    <p class="warn">{$t('尚未设置管理员密码。请在服务器本机执行 sag team admin-password set 后再试。')}</p>
   {/if}
   <form onsubmit={(event)=>{event.preventDefault();login(password);}}>
    <label for="admin-password">{$t('管理员密码')}</label>
    <input id="admin-password" type="password" bind:value={password} autocomplete="current-password" required/>
    <button class="primary" disabled={busy||!password.trim()}>{busy?$t('正在登录…'):$t('登录')}</button>
   </form>
   {#if error}<p class="error" role="alert">{error}</p>{/if}
  </section>
 {:else}
  {#if error}<p class="error" role="alert">{error}</p>{/if}
  {#if notice}<p class="notice" role="status">{notice}</p>{/if}

  <section class="panel">
   <h2>{$t('Team')}</h2>
   <div class="row">
    <input placeholder={$t('Team 名称')} bind:value={teamName}/>
    <button class="primary" disabled={busy||!teamName.trim()} onclick={createTeam}>{$t('创建 Team')}</button>
   </div>
   <table>
    <thead><tr><th>{$t('名称')}</th><th>ID</th><th>{$t('工作目录')}</th><th>Key</th><th>{$t('文档')}</th><th>{$t('状态')}</th></tr></thead>
    <tbody>
     {#each teams as team}
      <tr class:active={team.id===selected} onclick={()=>{selected=team.id;loadKeys();}}>
       <td>{team.name}</td><td><code>{team.id}</code></td><td><code>{team.root}</code></td>
       <td>{team.key_count}</td><td>{team.document_count}</td>
       <td>{team.status==='active'?$t('启用'):$t('已归档')}</td>
      </tr>
     {:else}
      <tr><td colspan="6">{$t('尚未创建 Team')}</td></tr>
     {/each}
    </tbody>
   </table>
  </section>

  {#if selectedTeam()}
   <section class="panel">
    <h2>{$t('Key')} · {selectedTeam()!.name}</h2>
    <div class="row">
     <input placeholder={$t('Key 名称')} bind:value={keyName}/>
     <label class="check"><input type="checkbox" bind:checked={read}/>{$t('读取')}</label>
     <label class="check"><input type="checkbox" bind:checked={write}/>{$t('写入')}</label>
     <label class="check"><input type="checkbox" bind:checked={remove}/>{$t('删除')}</label>
     <button class="primary" disabled={busy||!keyName.trim()||(!read&&!write&&!remove)} onclick={createKey}>{$t('创建 Key')}</button>
    </div>
    <p class="hint">{$t('Key 仅能访问本 Team 的工作目录。完整 Key 只在创建时显示一次。')}</p>
    {#if createdKey}
     <div class="secret">
      <strong>{$t('新 Key（仅显示一次）')}</strong>
      <code>{createdKey}</code>
      <button class="outline" onclick={()=>copy(createdKey)}>{$t('复制 Key')}</button>
      <strong>{$t('MCP 配置')}</strong>
      <pre>{mcpConfig}</pre>
      <button class="outline" onclick={()=>copy(mcpConfig)}>{$t('复制 MCP 配置')}</button>
      <p class="hint">{$t('MCP 地址')}：<code>{mcpUrl}</code></p>
     </div>
    {/if}
    <table>
     <thead><tr><th>{$t('名称')}</th><th>{$t('前缀')}</th><th>{$t('权限')}</th><th>{$t('状态')}</th><th>{$t('最后使用')}</th><th></th></tr></thead>
     <tbody>
      {#each keys as key}
       <tr>
        <td>{key.name}</td><td><code>{key.prefix}</code></td>
        <td>{key.permissions.read?$t('读'):''} {key.permissions.write?$t('写'):''} {key.permissions.delete?$t('删'):''}</td>
        <td>{key.status==='active'?$t('启用'):key.status==='disabled'?$t('已停用'):$t('已删除')}</td>
        <td>{formatTime(key.last_used_at)}</td>
        <td class="actions">
         {#if key.status==='active'}
          <button class="outline" onclick={()=>setStatus(key,'disabled')}>{$t('停用')}</button>
          <button class="outline danger" onclick={()=>revoke(key)}>{$t('删除')}</button>
         {:else if key.status==='disabled'}
          <button class="outline" onclick={()=>setStatus(key,'active')}>{$t('启用')}</button>
          <button class="outline danger" onclick={()=>revoke(key)}>{$t('删除')}</button>
         {/if}
        </td>
       </tr>
      {:else}
       <tr><td colspan="6">{$t('该 Team 尚未创建 Key')}</td></tr>
      {/each}
     </tbody>
    </table>
   </section>
  {/if}

  <section class="panel">
   <h2>{$t('审计记录')}</h2>
   <table>
    <thead><tr><th>{$t('时间')}</th><th>{$t('操作者')}</th><th>{$t('动作')}</th><th>{$t('对象')}</th><th>{$t('详情')}</th></tr></thead>
    <tbody>
     {#each audit as entry}
      <tr>
       <td>{formatTime(entry.created_at)}</td><td>{entry.actor}</td>
       <td><code>{entry.action}</code></td><td><code>{entry.target}</code></td><td>{entry.detail}</td>
      </tr>
     {:else}
      <tr><td colspan="5">{$t('暂无记录')}</td></tr>
     {/each}
    </tbody>
   </table>
  </section>
 {/if}
</main>

<style>
 .admin{max-width:1180px;margin:0 auto;padding:24px 16px 48px;display:grid;gap:16px;color:var(--color-text,#1b1b1b);font-family:inherit}
 header{display:flex;align-items:center;justify-content:space-between;gap:16px}
 .brand{display:flex;align-items:center;gap:10px}.brand :global(img){width:28px;height:28px}.brand h1{margin:0;font-size:20px}
 .panel{background:var(--color-paper,#fff);border:1px solid var(--color-rule,#e3e3e3);border-radius:14px;padding:16px;display:grid;gap:12px}
 .panel h2{margin:0;font-size:16px}
 .row{display:flex;flex-wrap:wrap;gap:8px;align-items:center}
 .check{display:flex;align-items:center;gap:4px;font-size:13px}
 input{font:inherit;padding:7px 10px;border:1px solid var(--color-rule,#ddd);border-radius:8px;min-width:0}
 .row input{flex:1 1 220px}
 button{font:inherit;padding:7px 12px;border-radius:8px;border:1px solid transparent;cursor:pointer}
 button.primary{background:#2f6feb;color:#fff}
 button.outline{background:transparent;border-color:var(--color-rule,#ccc);color:inherit}
 button.outline.danger{color:#b3261e}
 button[disabled]{opacity:.55;cursor:not-allowed}
 table{width:100%;border-collapse:collapse;font-size:13px}
 th,td{text-align:left;padding:7px 8px;border-bottom:1px solid var(--color-rule,#eee);vertical-align:top}
 tbody tr.active{background:rgba(47,111,235,.08)}
 tbody tr[onclick]{cursor:pointer}
 code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;word-break:break-all}
 pre{background:#0f1115;color:#e6edf3;padding:10px;border-radius:8px;overflow:auto;font-size:12px;margin:0}
 .secret{display:grid;gap:8px;border:1px dashed var(--color-rule,#ccc);border-radius:10px;padding:12px}
 .hint,.warn{color:#6b6b6b;font-size:13px;margin:0}
 .warn{color:#8a5a00}
 .error{color:#b3261e;margin:0}
 .notice{color:#0f6b3f;margin:0}
 .actions{display:flex;gap:6px;flex-wrap:wrap}
 .login{max-width:420px}
 .login form{display:grid;gap:8px}
</style>
