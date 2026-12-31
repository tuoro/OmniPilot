-- 每下载器显式路径映射：将下载器报告的远程路径前缀映射到本机媒体库可访问的
-- 本地路径前缀。默认空数组表示不映射（未映射的同名同大小做种文件由安全删除
-- 的 Fail-Closed 护栏阻断，绝不静默裸删本地做种文件）。
ALTER TABLE downloaders ADD COLUMN path_mappings_json TEXT NOT NULL DEFAULT '[]';
