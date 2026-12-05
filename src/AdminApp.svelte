<script lang="ts">
 import {onMount,tick} from 'svelte';
 import {t,setLanguage,resolveBrowserLanguage,language,interfaceLocales} from './lib/i18n';
 import {logo} from './lib/icons';
 import {displayName} from './lib/product';
 import * as api from './lib/admin-connection';
 import {applyTheme,watchSystemTheme} from './lib/theme';
 import Modal from './components/ui/Modal.svelte';

 type Team=api.AdminTeam;
 type Key=api.AdminKey;

 let configured=true,token=api.adminToken(),busy=false,error='',notice='',password='';
 let teams:Team[]=[],selected='',keys:Key[]=[],audit:any[]=[],auditAll=false;
 let teamName='',keyName='',read=true,write=false,remove=false;
 let createdKey='',mcpConfig='',mcpUrl='',secretSaved=false;
 let teamError='',keyError='';
 let revoking:Key|null=null,revokeError='';
 let apiStatus:any=null;
 let teamInput:HTMLInputElement|null=null,keyInput:HTMLInputElement|null=null;
 let teamErrorNode:HTMLParagraphElement|null=null,keyErrorNode:HTMLParagraphElement|null=null,loginErrorNode:HTMLParagraphElement|null=null;

 let selectedTeam:Team|undefined;

 $: selectedTeam=teams.find(team=>team.id===selected);
 $: dateFormatter=new Intl.DateTimeFormat(interfaceLocales[$language].format,{dateStyle:'short',timeStyle:'short'});
 $: if(typeof document!=='undefined'&&token)syncSelection(selected);

 function formatTime(value?:number|null){
  if(!value)return $t('从未');
  return dateFormatter.format(new Date(value));
 }
 /** Keep the selected team in the address so a reload or a shared link keeps it. */
 function syncSelection(value:string){
  const url=new URL(location.href);
  if(value)url.searchParams.set('team',value);else url.searchParams.delete('team');
  history.replaceState(null,'',url);
 }
 function selectTeam(id:string){
  selected=id;
  syncSelection(id);
  void loadKeys();
 }
 async function refresh(){
  error='';
  try{
   const [teamList,status]=await Promise.all([api.adminTeams(),api.adminStatus()]);
   teams=teamList.teams;
   apiStatus=status.api;
   if(status.theme)applyTheme(status.theme);
   if(!selected&&teams.length)selected=teams[0].id;
   if(selected)await loadKeys();
   await loadAudit();
  }catch(e){error=e instanceof Error?e.message:String(e);}
 }
 async function loadKeys(){
  if(!selected){keys=[];return;}
  try{keys=(await api.adminKeys(selected)).keys;}catch(e){error=e instanceof Error?e.message:String(e);}
 }
 async function loadAudit(){
  try{audit=(await api.adminAudit(auditAll?undefined:selected||undefined)).entries;}catch(e){error=e instanceof Error?e.message:String(e);}
 }
 async function login(password:string){
  busy=true;error='';
  try{
   const session=await api.adminLogin(password);
   api.setAdminToken(session.token);
   token=session.token;
   await refresh();
  }catch(e){
   error=e instanceof Error?e.message:String(e);
   await tick();
   loginErrorNode?.focus();
  }
  finally{busy=false;}
 }
 async function signOut(){
  try{await api.adminLogout();}catch{/* the session is dropped locally anyway */}
  api.setAdminToken('');
  token='';
  teams=[];keys=[];audit=[];
  syncSelection('');
 }
 async function createTeam(){
  busy=true;teamError='';notice='';
  try{
   const team=await api.adminCreateTeam(teamName.trim());
   teamName='';
   selected=team.id;
   await refresh();
   notice=$t('Team 已创建');
  }catch(e){
   teamError=e instanceof Error?e.message:String(e);
   await tick();
   teamErrorNode?.focus();
  }
  finally{busy=false;}
 }
 async function createKey(){
  busy=true;keyError='';notice='';createdKey='';mcpConfig='';secretSaved=false;
  try{
   const result=await api.adminCreateKey(selected,keyName.trim(),{read,write,delete:remove});
   keyName='';
   createdKey=result.key;
   const url=`${apiStatus?.local_url??''}/mcp`;
   mcpUrl=url;
   mcpConfig=JSON.stringify({mcpServers:{'sag-wiki':{type:'http',url,headers:{Authorization:`Bearer ${result.key}`}}}},null,2);
   await refresh();
   notice=$t('Key 已创建，请立即复制并妥善保管');
  }catch(e){
   keyError=e instanceof Error?e.message:String(e);
   await tick();
   keyErrorNode?.focus();
  }
  finally{busy=false;}
 }
 async function setStatus(key:Key,status:'active'|'disabled'){
  error='';
  try{await api.adminSetKeyStatus(selected,key.id,status);await refresh();}catch(e){error=e instanceof Error?e.message:String(e);}
 }
 function askRevoke(key:Key){revoking=key;revokeError='';}
 async function revoke(){
  if(!revoking)return;
  busy=true;revokeError='';
  try{await api.adminRevokeKey(selected,revoking.id);revoking=null;await refresh();}catch(e){revokeError=e instanceof Error?e.message:String(e);}
  finally{busy=false;}
 }
 async function copy(text:string){
  try{await navigator.clipboard.writeText(text);notice=$t('已复制');}catch{notice=$t('复制失败，请手动选择');}
 }
 /** The secret is only shown once, so it stays on screen until it is acknowledged. */
 function acknowledgeSecret(){
  secretSaved=true;
  createdKey='';
  mcpConfig='';
 }
 function beforeUnload(event:BeforeUnloadEvent){
  if(!createdKey)return;
  event.preventDefault();
  event.returnValue='';
 }
 onMount(()=>{
  setLanguage(resolveBrowserLanguage(navigator.language));
  const stopTheme=watchSystemTheme();
  const requested=new URLSearchParams(location.search).get('team');
  if(requested)selected=requested;
  window.addEventListener('beforeunload',beforeUnload);
  void (async()=>{
   try{configured=(await api.adminBootstrap()).configured;}catch{configured=true;}
   if(token)await refresh();
  })();
  return ()=>{stopTheme();window.removeEventListener('beforeunload',beforeUnload);};
 });
</script>

<a class="skip" href="#admin-main">{$t('跳转到主内容')}</a>

<main class="admin" id="admin-main">
 <header>
  <div class="brand">{@html logo}<h1>{$displayName} · {$t('团队管理后台')}</h1></div>
  {#if token}<button class="outline" onclick={signOut}>{$t('退出')}</button>{/if}
 </header>

 {#if !token}
  <section class="panel login">
   <h2>{$t('管理员登录')}</h2>
   {#if !configured}
    <p class="warn">{$t('尚未设置管理员密码。请在服务器本机执行 ')}<code translate="no">sag team admin-password set</code>{$t(' 后再试。')}</p>
   {/if}
   <form onsubmit={(event)=>{event.preventDefault();login(password);}}>
    <label for="admin-password">{$t('管理员密码')}</label>
    <input id="admin-password" name="admin-password" type="password" bind:value={password} autocomplete="current-password" required/>
    <button class="primary" disabled={busy||!password.trim()}>{busy?$t('正在登录…'):$t('登录')}</button>
   </form>
   {#if error}<p class="error" role="alert" tabindex="-1" bind:this={loginErrorNode}>{error}</p>{/if}
  </section>
 {:else}
  {#if error}<p class="error" role="alert" tabindex="-1">{error}</p>{/if}
  {#if notice}<p class="notice" role="status">{notice}</p>{/if}

  <section class="panel">
   <h2>{$t('Team')}</h2>
   <div class="row">
    <div class="field">
     <label for="team-name">{$t('Team 名称')}</label>
     <input id="team-name" name="team-name" bind:value={teamName} bind:this={teamInput} autocomplete="off" spellcheck="false" placeholder={$t('例如：研发知识库…')}/>
    </div>
    <button class="primary" disabled={busy||!teamName.trim()} onclick={createTeam}>{busy?$t('正在创建…'):$t('创建 Team')}</button>
   </div>
   {#if teamError}<p class="error" role="alert" tabindex="-1" bind:this={teamErrorNode}>{teamError}</p>{/if}
   <table>
    <thead><tr><th>{$t('名称')}</th><th>ID</th><th>{$t('工作目录')}</th><th class="number">{$t('Key')}</th><th class="number">{$t('文档')}</th><th>{$t('状态')}</th></tr></thead>
    <tbody>
     {#each teams as team}
      <tr class:active={team.id===selected}>
       <td><button class="row-select" aria-pressed={team.id===selected} onclick={()=>selectTeam(team.id)}>{team.name}</button></td>
       <td><code translate="no">{team.id}</code></td>
       <td class="path" title={team.root}><code translate="no">{team.root}</code></td>
       <td class="number">{team.key_count}</td><td class="number">{team.document_count}</td>
       <td>{team.status==='active'?$t('启用'):$t('已归档')}</td>
      </tr>
     {:else}
      <tr><td colspan="6">{$t('尚未创建 Team')}</td></tr>
     {/each}
    </tbody>
   </table>
  </section>

  {#if selectedTeam}
   <section class="panel">
    <h2>{$t('Key')} · {selectedTeam.name}</h2>
    <div class="row">
     <div class="field">
      <label for="key-name">{$t('Key 名称')}</label>
      <input id="key-name" name="key-name" bind:value={keyName} bind:this={keyInput} autocomplete="off" spellcheck="false" placeholder={$t('例如：codex-ingest…')}/>
     </div>
     <label class="check"><input type="checkbox" bind:checked={read}/>{$t('读取')}</label>
     <label class="check"><input type="checkbox" bind:checked={write}/>{$t('写入')}</label>
     <label class="check"><input type="checkbox" bind:checked={remove}/>{$t('删除')}</label>
     <button class="primary" disabled={busy||!keyName.trim()||(!read&&!write&&!remove)} onclick={createKey}>{busy?$t('正在创建…'):$t('创建 Key')}</button>
    </div>
    {#if keyError}<p class="error" role="alert" tabindex="-1" bind:this={keyErrorNode}>{keyError}</p>{/if}
    <p class="hint">{$t('Key 仅能访问本 Team 的工作目录。完整 Key 只在创建时显示一次。')}</p>
    <table>
     <thead><tr><th>{$t('名称')}</th><th>{$t('前缀')}</th><th>{$t('权限')}</th><th>{$t('状态')}</th><th>{$t('最后使用')}</th><th></th></tr></thead>
     <tbody>
      {#each keys as key}
       <tr>
        <td class="truncate" title={key.name}>{key.name}</td><td class="number"><code translate="no">{key.prefix}</code></td>
        <td>{key.permissions.read?$t('读'):''} {key.permissions.write?$t('写'):''} {key.permissions.delete?$t('删'):''}</td>
        <td>{key.status==='active'?$t('启用'):key.status==='disabled'?$t('已停用'):$t('已删除')}</td>
        <td>{formatTime(key.last_used_at)}</td>
        <td class="actions">
         {#if key.status==='active'}
          <button class="outline" onclick={()=>setStatus(key,'disabled')}>{$t('停用')}</button>
          <button class="outline danger" onclick={()=>askRevoke(key)}>{$t('删除')}</button>
         {:else if key.status==='disabled'}
          <button class="outline" onclick={()=>setStatus(key,'active')}>{$t('启用')}</button>
          <button class="outline danger" onclick={()=>askRevoke(key)}>{$t('删除')}</button>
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
   <div class="panel-head">
    <h2>{$t('审计记录')}{#if selected&&!auditAll} · {selectedTeam?.name??selected}{/if}</h2>
    <button class="outline" onclick={()=>{auditAll=!auditAll;void loadAudit();}}>{auditAll?$t('只看当前 Team'):$t('显示全部团队')}</button>
   </div>
   <table>
    <thead><tr><th>{$t('时间')}</th><th>{$t('操作者')}</th><th>{$t('动作')}</th><th>{$t('对象')}</th><th>{$t('详情')}</th></tr></thead>
    <tbody>
     {#each audit as entry}
      <tr>
       <td class="number">{formatTime(entry.created_at)}</td><td>{entry.actor}</td>
       <td><code translate="no">{entry.action}</code></td>
       <td class="truncate" title={entry.target}><code translate="no">{entry.target}</code></td>
       <td class="truncate" title={entry.detail}>{entry.detail}</td>
      </tr>
     {:else}
      <tr><td colspan="5">{$t('暂无记录')}</td></tr>
     {/each}
    </tbody>
   </table>
  </section>
 {/if}
</main>

{#if revoking}
 <Modal label={$t('删除 Key')} onClose={()=>{if(!busy)revoking=null;}}>
  <div class="dialog-head"><h2>{$t('删除 Key')}</h2></div>
  <div class="dialog-body">
   <p>{$t('删除后此 Key 立即失效，无法恢复，只能重新创建。请确认 Key 名称。')}</p>
   <strong>{revoking.name}</strong>
   {#if revokeError}<p class="error" role="alert" tabindex="-1">{revokeError}</p>{/if}
  </div>
  <div class="dialog-footer">
   <button class="outline" disabled={busy} onclick={()=>revoking=null}>{$t('取消')}</button>
   <button class="primary danger" disabled={busy} onclick={revoke}>{busy?$t('正在删除…'):$t('确认删除')}</button>
  </div>
 </Modal>
{/if}

{#if createdKey}
 <Modal label={$t('新 Key（仅显示一次）')} onClose={()=>{/* the secret stays until it is acknowledged */}}>
  <div class="dialog-head"><h2>{$t('新 Key（仅显示一次）')}</h2></div>
  <div class="dialog-body secret">
   <p class="hint">{$t('完整 Key 只显示这一次。关闭前请先复制并妥善保管。')}</p>
   <strong>{$t('Key')}</strong>
   <code translate="no">{createdKey}</code>
   <button class="outline" onclick={()=>copy(createdKey)}>{$t('复制 Key')}</button>
   <strong>{$t('MCP 配置')}</strong>
   <pre translate="no">{mcpConfig}</pre>
   <button class="outline" onclick={()=>copy(mcpConfig)}>{$t('复制 MCP 配置')}</button>
   <p class="hint">{$t('MCP 地址')}：<code translate="no">{mcpUrl}</code></p>
  </div>
  <div class="dialog-footer">
   <button class="primary" data-autofocus onclick={acknowledgeSecret}>{$t('我已保存')}</button>
  </div>
 </Modal>
{/if}

<style>
 .skip{position:absolute;left:-9999px;top:0;padding:8px 12px;background:var(--color-paper);color:var(--color-ink);z-index:5}
 .skip:focus{left:8px;top:8px}
 .admin{max-width:1180px;margin:0 auto;padding:24px 16px 48px;display:grid;gap:16px;color:var(--color-ink);font-family:var(--font-body)}
 header{display:flex;align-items:center;justify-content:space-between;gap:16px}
 .brand{display:flex;align-items:center;gap:10px}.brand :global(img){width:28px;height:28px}.brand h1{margin:0;font-size:20px;text-wrap:balance}
 .panel{background:var(--color-paper);border:1px solid var(--color-rule);border-radius:var(--radius-lg);padding:16px;display:grid;gap:12px}
 .panel h2{margin:0;font-size:16px;text-wrap:balance}
 .panel-head{display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap}
 .row{display:flex;flex-wrap:wrap;gap:8px;align-items:flex-end}
 .field{display:grid;gap:4px;flex:1 1 220px;min-width:0}
 .field label{font-size:12px;color:var(--color-muted)}
 .check{display:flex;align-items:center;gap:4px;font-size:13px;white-space:nowrap;padding-bottom:7px}
 input{font:inherit;padding:7px 10px;border:1px solid var(--color-rule);border-radius:var(--radius-sm);background:var(--color-paper);color:var(--color-ink);min-width:0}
 .field input{width:100%}
 button{font:inherit;padding:7px 12px;border-radius:var(--radius-sm);border:1px solid transparent;cursor:pointer;touch-action:manipulation}
 button.primary{background:var(--color-accent);color:var(--color-accent-ink)}
 button.primary.danger{background:var(--color-danger);color:#fff}
 button.outline{background:transparent;border-color:var(--color-rule);color:var(--color-ink)}
 button.outline.danger{color:var(--color-danger)}
 button:not(:disabled):hover{filter:brightness(.94)}
 button.outline:not(:disabled):hover{background:var(--color-hover)}
 button:not(:disabled):active{transform:translateY(1px)}
 button[disabled]{opacity:.55;cursor:not-allowed}
 table{width:100%;border-collapse:collapse;font-size:13px}
 th,td{text-align:left;padding:7px 8px;border-bottom:1px solid var(--color-rule);vertical-align:top}
 th{white-space:nowrap;font-weight:600;color:var(--color-muted)}
 td.number,th.number{font-variant-numeric:tabular-nums}
 tbody tr.active{background:var(--color-selected)}
 .row-select{background:transparent;border:0;padding:0;color:inherit;text-align:left;cursor:pointer;max-width:220px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
 .row-select:hover{text-decoration:underline;filter:none}
 .row-select:active{transform:none}
 code{font-family:var(--font-mono);word-break:break-all}
 td.path code{display:block;max-width:420px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
 td.truncate{max-width:220px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
 pre{background:var(--color-panel);color:var(--color-ink);padding:10px;border-radius:var(--radius-sm);overflow:auto;font-size:12px;margin:0;white-space:pre-wrap;word-break:break-all}
 .hint,.warn{color:var(--color-muted);font-size:13px;margin:0}
 .warn{color:var(--color-danger)}
 .error{color:var(--color-danger);margin:0}
 .error:focus{outline:2px solid var(--color-focus);outline-offset:2px}
 .notice{color:var(--color-success);margin:0}
 .actions{display:flex;gap:6px;flex-wrap:wrap}
 .login{max-width:420px}
 .login form{display:grid;gap:8px}
 .login label{font-size:12px;color:var(--color-muted)}
 .dialog-head h2{margin:0 0 10px;font-size:18px;text-wrap:balance}
 .dialog-body{display:grid;gap:10px;margin-bottom:16px}
 .dialog-body strong{font-size:14px;overflow-wrap:anywhere}
 .dialog-footer{display:flex;justify-content:flex-end;gap:8px}
 .secret code{word-break:break-all;display:block;padding:8px 10px;background:var(--color-panel);border-radius:var(--radius-sm)}
</style>
