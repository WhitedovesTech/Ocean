(() => {
  const finish = () => {
    globalThis.__oceanPreviewComposition?.resolve();
    delete globalThis.__oceanPreviewComposition;
  };
  document.addEventListener(
    "compositionstart",
    () => {
      finish();
      globalThis.__oceanPreviewComposition = Promise.withResolvers();
    },
    true,
  );
  document.addEventListener("compositionend", finish, true);
  document.addEventListener("blur", finish, true);
})();
