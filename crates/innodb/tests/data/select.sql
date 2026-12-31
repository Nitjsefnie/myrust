SET time_zone='+00:00';
USE fx;
SELECT 'redundant',id,ti,bu,f,d,de,y,dt,t,dtm,ts,c1,c4,v,CONCAT('0x',HEX(vb)),e+0,s+0,CONCAT('0x',LPAD(HEX(bi),10,'0')),CONCAT('0x',HEX(bl)) FROM redundant ORDER BY id;
SELECT 'compact',id,ti,bu,f,d,de,y,dt,t,dtm,ts,c1,c4,v,CONCAT('0x',HEX(vb)),e+0,s+0,CONCAT('0x',LPAD(HEX(bi),10,'0')),CONCAT('0x',HEX(bl)) FROM `compact` ORDER BY id;
SELECT 'dynamic',id,ti,bu,f,d,de,y,dt,t,dtm,ts,c1,c4,v,CONCAT('0x',HEX(vb)),e+0,s+0,CONCAT('0x',LPAD(HEX(bi),10,'0')),CONCAT('0x',HEX(bl)) FROM dynamic ORDER BY id;
SELECT 'inst_redundant',n2,b,n3,c,x FROM inst_redundant;
SELECT 'inst_dynamic',n2,b,n3,c,x FROM inst_dynamic;
SELECT 'lob_versions',id,JSON_STORAGE_SIZE(j) FROM lob_versions;
