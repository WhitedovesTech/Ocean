//! The two scripts Node appends to the pages it serves, byte for byte, from
//! `packages/shared/src/htmlRender/assets.generated.ts`.

/// `HTML_RENDER_ESCAPE_SCRIPT`.
pub(crate) const HTML_ESCAPE: &str = concat!(
    "<script>",
    r#""use strict";(()=>{var n="ocean/notifications/keydown";window.parent!==window&&window.addEventListener("keydown",o=>{if(!o.isTrusted||o.key!=="Escape"||o.isComposing||o.repeat||document.fullscreenElement||document.querySelector(":modal"))return;let e=t=>{t!==o||o.defaultPrevented||o.cancelBubble||window.parent.postMessage({jsonrpc:"2.0",method:n,params:{key:o.key,code:o.code}},"*")};window.addEventListener("keydown",e),setTimeout(()=>window.removeEventListener("keydown",e))},!0);})();"#,
    "</script>"
);

/// `FILE_PREVIEW_SCROLL_SCRIPT`.
pub(crate) const FILE_PREVIEW_SCROLL: &str = concat!(
    "<script>",
    r#""use strict";(()=>{var E="ocean/notifications/file-preview-scroll",i="ocean/file-preview/restore-scroll",r="ocean/notifications/file-preview-scroll-restored";var o=window.parent;if(o!==window){let e=0;window.addEventListener("scroll",()=>{e||(e=requestAnimationFrame(()=>{e=0,o.postMessage({jsonrpc:"2.0",method:E,params:{x:scrollX,y:scrollY}},"*")}))},{passive:!0}),window.addEventListener("message",({source:c,data:t})=>{if(c!==o||t?.jsonrpc!=="2.0"||t.method!==i)return;let{x:n,y:s}=t.params??{};typeof n!="number"||typeof s!="number"||(window.scrollTo({left:n,top:s,behavior:"instant"}),o.postMessage({jsonrpc:"2.0",method:r},"*"))})}})();"#,
    "</script>"
);
