// Admin plane client. The administrator password is exchanged for a short
// lived session token that is kept in sessionStorage only.
const tokenKey='sag.admin.token';

let token='';

/** Read the session token from storage on every call so a second tab that
 * signs in or out is not served a stale value. */
export function adminToken(){
 token=typeof sessionStorage!=='undefined'?sessionStorage.getItem(tokenKey)??'':token;
 return token;
}

export function setAdminToken(value:string){
 token=value;
 if(typeof sessionStorage==='undefined')return;
 if(value)sessionStorage.setItem(tokenKey,value);
 else sessionStorage.removeItem(tokenKey);
}

async function request<T>(path:string,init?:{method?:string;body?:unknown}):Promise<T>{
 const headers:Record<string,string>={'Content-Type':'application/json'};
 if(token)headers['X-Sag-Admin-Token']=token;
 const result=await fetch(path,{
  method:init?.method??'GET',
  headers,
  body:init?.body===undefined?undefined:JSON.stringify(init.body),
  cache:'no-store',
 });
 let value:any={};
 try{value=await result.json();}catch{/* empty body */}
 if(result.status===401){
  setAdminToken('');
  throw new Error('管理员会话已失效，请重新登录');
 }
 if(!result.ok)throw new Error(value?.error?.message??`请求失败（${result.status}）`);
 return value as T;
}

export interface AdminTeam{
 id:string;
 name:string;
 root:string;
 status:'active'|'archived';
 created_at:number;
 key_count:number;
 document_count:number;
}

export interface AdminKey{
 id:string;
 team_id:string;
 name:string;
 prefix:string;
 permissions:{read:boolean;write:boolean;delete:boolean};
 status:'active'|'disabled'|'deleted';
 created_at:number;
 last_used_at?:number|null;
}

export const adminBootstrap=()=>request<{configured:boolean}>('/admin/session');
export const adminLogin=(password:string)=>request<{token:string;expires_at:number}>('/admin/session',{method:'POST',body:{password}});
export const adminLogout=()=>request<{closed:boolean}>('/admin/session',{method:'DELETE'});
export const adminStatus=()=>request<{admin_password_configured:boolean;api:any;theme?:string}>('/admin/api/status');
export const adminTeams=()=>request<{teams:AdminTeam[]}>('/admin/api/teams');
export const adminCreateTeam=(name:string)=>request<AdminTeam>('/admin/api/teams',{method:'POST',body:{name}});
export const adminRenameTeam=(id:string,name:string)=>request<{updated:boolean}>(`/admin/api/teams/${id}`,{method:'PATCH',body:{name}});
export const adminArchiveTeam=(id:string)=>request<{updated:boolean}>(`/admin/api/teams/${id}`,{method:'PATCH',body:{archived:true}});
export const adminKeys=(teamId:string)=>request<{keys:AdminKey[]}>(`/admin/api/teams/${teamId}/keys`);
export const adminCreateKey=(teamId:string,name:string,permissions:{read:boolean;write:boolean;delete:boolean})=>request<AdminKey&{key:string}>(`/admin/api/teams/${teamId}/keys`,{method:'POST',body:{name,permissions}});
export const adminSetKeyStatus=(teamId:string,keyId:string,status:'active'|'disabled')=>request<AdminKey>(`/admin/api/teams/${teamId}/keys/${keyId}`,{method:'PATCH',body:{status}});
export const adminRevokeKey=(teamId:string,keyId:string)=>request<AdminKey>(`/admin/api/teams/${teamId}/keys/${keyId}`,{method:'DELETE'});
export const adminAudit=(teamId?:string)=>request<{entries:any[]}>(`/admin/api/audit${teamId?`?team_id=${encodeURIComponent(teamId)}`:''}`);
