let preference='light';

/** Keep the browser chrome in step with the page background. */
function updateThemeColor(){
 if(typeof document==='undefined')return;
 try{
  const paper=getComputedStyle(document.documentElement).getPropertyValue('--color-paper').trim();
  const meta=document.querySelector('meta[name="theme-color"]');
  if(meta&&paper)meta.setAttribute('content',paper);
 }catch{
  // Some environments do not expose custom properties; the page keeps its own
  // background and the browser chrome simply stays on the previous colour.
 }
}

export function applyTheme(theme:string){
 preference=theme;
 document.documentElement.dataset.theme=theme==='system'
  ?(window.matchMedia('(prefers-color-scheme: dark)').matches?'dark':'light')
  :theme;
 updateThemeColor();
}

export function watchSystemTheme(){
 const media=window.matchMedia('(prefers-color-scheme: dark)');
 const update=()=>{if(preference==='system')applyTheme(preference)};
 media.addEventListener('change',update);
 return ()=>media.removeEventListener('change',update);
}
