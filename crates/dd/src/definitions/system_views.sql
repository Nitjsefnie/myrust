CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.ADMINISTRABLE_ROLE_AUTHORIZATIONS AS SELECT *
FROM INFORMATION_SCHEMA.APPLICABLE_ROLES
WHERE IS_GRANTABLE='YES'

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.APPLICABLE_ROLES AS WITH RECURSIVE role_graph (c_parent_user, c_parent_host,                                 c_from_user, c_from_host,                                 c_to_user, c_to_host, role_path,                                 c_with_admin, c_enabled) AS   ((SELECT       INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),       INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),       CAST('' as CHAR(64) CHARSET utf8mb4),       CAST('' as CHAR(255) CHARSET utf8mb4),       CAST(SHA2(CONCAT(QUOTE(INTERNAL_GET_USERNAME()),'@',                        QUOTE(INTERNAL_GET_HOSTNAME())), 256)            AS CHAR(17000) CHARSET utf8mb4),       CAST('N' as CHAR(1) CHARSET utf8mb4),       FALSE     UNION       SELECT         INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),         ROLE_NAME, ROLE_HOST,         INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),         CAST(SHA2(CONCAT(QUOTE(ROLE_NAME),'@',                   CONVERT(QUOTE(ROLE_HOST) using utf8mb4)), 256)              AS CHAR(17000) CHARSET utf8mb4),         CAST('N' as CHAR(1) CHARSET utf8mb4),         FALSE       FROM JSON_TABLE(INTERNAL_GET_MANDATORY_ROLES_JSON(),            '$[*]' COLUMNS (            ROLE_NAME VARCHAR(255) CHARSET utf8mb4 PATH '$.ROLE_NAME',             ROLE_HOST VARCHAR(255) CHARSET utf8mb4 PATH '$.ROLE_HOST')             ) mandatory_roles       WHERE CONCAT(QUOTE(ROLE_NAME),'@',                    CONVERT(QUOTE(ROLE_HOST) using utf8mb4)) NOT IN             (SELECT CONCAT(QUOTE(FROM_USER),'@',                        CONVERT(QUOTE(FROM_HOST) using utf8mb4))              FROM mysql.role_edges              WHERE TO_USER = INTERNAL_GET_USERNAME() AND              CONVERT(TO_HOST using utf8mb4) = INTERNAL_GET_HOSTNAME())   )   UNION     SELECT c_parent_user, c_parent_host,       FROM_USER, FROM_HOST, TO_USER, TO_HOST,       IF(LOCATE(SHA2(CONCAT(QUOTE(FROM_USER),'@',                      CONVERT(QUOTE(FROM_HOST) using utf8mb4)), 256),                 role_path) = 0,          CONCAT(role_path,'->', SHA2(CONCAT(QUOTE(FROM_USER),'@',           CONVERT(QUOTE(FROM_HOST) using utf8mb4)), 256)), NULL),       WITH_ADMIN_OPTION,       IF(c_enabled OR        INTERNAL_IS_ENABLED_ROLE(FROM_USER, FROM_HOST), TRUE, FALSE)     FROM mysql.role_edges, role_graph     WHERE TO_USER = c_from_user AND           CONVERT(TO_HOST using utf8mb4)= c_from_host AND           role_path IS NOT NULL) SELECT DISTINCT
  c_parent_user AS USER,
  c_parent_host AS HOST,
  c_to_user AS GRANTEE,
  c_to_host AS GRANTEE_HOST,
  c_from_user AS ROLE_NAME,
  c_from_host AS ROLE_HOST,
  IF(c_with_admin = 'N', 'NO', 'YES') AS IS_GRANTABLE,
   (SELECT IF(COUNT(*), 'YES', 'NO')    FROM mysql.default_roles    WHERE DEFAULT_ROLE_USER = c_from_user AND          CONVERT(DEFAULT_ROLE_HOST using utf8mb4)= c_from_host AND          USER = c_parent_user AND          CONVERT(HOST using utf8mb4) = c_parent_host)  AS IS_DEFAULT,
  IF(INTERNAL_IS_MANDATORY_ROLE(c_from_user, c_from_host), 'YES', 'NO')  AS IS_MANDATORY
FROM role_graph
WHERE c_to_user != ''

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.CHARACTER_SETS AS SELECT
  cs.name AS CHARACTER_SET_NAME,
  col.name AS DEFAULT_COLLATE_NAME,
  cs.comment AS DESCRIPTION,
  cs.mb_max_length AS MAXLEN
FROM mysql.character_sets cs
  JOIN mysql.collations col ON cs.default_collation_id=col.id 

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.CHECK_CONSTRAINTS AS SELECT
  cat.name{fs} AS CONSTRAINT_CATALOG,
  sch.name{fs} AS CONSTRAINT_SCHEMA,
  cc.name AS CONSTRAINT_NAME,
  cc.check_clause_utf8 AS CHECK_CLAUSE
FROM mysql.check_constraints cc
  JOIN mysql.tables tbl ON cc.table_id=tbl.id
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
WHERE CAN_ACCESS_TABLE(sch.name, tbl.name)
  AND IS_VISIBLE_DD_OBJECT(tbl.hidden)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.COLLATION_CHARACTER_SET_APPLICABILITY AS SELECT
  col.name AS COLLATION_NAME,
  cs.name AS CHARACTER_SET_NAME
FROM mysql.character_sets cs
  JOIN mysql.collations col ON cs.id = col.character_set_id 

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.COLLATIONS AS SELECT
  col.name AS COLLATION_NAME,
  cs.name AS CHARACTER_SET_NAME,
  col.id AS ID,
  IF(EXISTS(SELECT * FROM mysql.character_sets           WHERE mysql.character_sets.default_collation_id= col.id),   'Yes','') AS IS_DEFAULT,
  IF(col.is_compiled,'Yes','') AS IS_COMPILED,
  col.sort_length AS SORTLEN,
  col.pad_attribute AS PAD_ATTRIBUTE
FROM mysql.collations col
  JOIN mysql.character_sets cs ON col.character_set_id=cs.id 

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.COLUMN_STATISTICS AS SELECT
  SCHEMA_NAME AS SCHEMA_NAME,
  TABLE_NAME AS TABLE_NAME,
  COLUMN_NAME AS COLUMN_NAME,
  HISTOGRAM AS HISTOGRAM
FROM mysql.column_statistics
WHERE CAN_ACCESS_TABLE(SCHEMA_NAME, TABLE_NAME)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.COLUMNS AS SELECT
  cat.name{fs} AS TABLE_CATALOG,
  sch.name{fs} AS TABLE_SCHEMA,
  tbl.name{fs} AS TABLE_NAME,
  col.name COLLATE utf8mb3_tolower_ci AS COLUMN_NAME,
  col.ordinal_position AS ORDINAL_POSITION,
  col.default_value_utf8 AS COLUMN_DEFAULT,
  IF (col.is_nullable = 1, 'YES','NO') AS IS_NULLABLE,
  SUBSTRING_INDEX(SUBSTRING_INDEX(col.column_type_utf8, '(', 1),' ', 1) AS DATA_TYPE,
  INTERNAL_DD_CHAR_LENGTH(col.type, col.char_length, coll.name, 0) AS CHARACTER_MAXIMUM_LENGTH,
  INTERNAL_DD_CHAR_LENGTH(col.type, col.char_length, coll.name, 1) AS CHARACTER_OCTET_LENGTH,
  IF (col.numeric_precision = 0, NULL, col.numeric_precision) AS NUMERIC_PRECISION,
  IF (col.numeric_scale = 0 && col.numeric_precision = 0,    NULL, col.numeric_scale) AS NUMERIC_SCALE,
  col.datetime_precision AS DATETIME_PRECISION,
  CASE col.type  WHEN 'MYSQL_TYPE_STRING' THEN (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_VAR_STRING' THEN (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_VARCHAR' THEN (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_TINY_BLOB' THEN (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_MEDIUM_BLOB' THEN (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_BLOB' THEN (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_VECTOR' THEN (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_LONG_BLOB' THEN (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_ENUM' THEN (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_SET' THEN (IF (cs.name='binary',NULL, cs.name))  ELSE NULL END AS CHARACTER_SET_NAME,
  CASE col.type  WHEN 'MYSQL_TYPE_STRING' THEN (IF (cs.name='binary',NULL, coll.name))  WHEN 'MYSQL_TYPE_VAR_STRING' THEN     (IF (cs.name='binary',NULL, coll.name))  WHEN 'MYSQL_TYPE_VARCHAR' THEN (IF (cs.name='binary',NULL, coll.name))  WHEN 'MYSQL_TYPE_TINY_BLOB' THEN (IF (cs.name='binary',NULL, coll.name))  WHEN 'MYSQL_TYPE_MEDIUM_BLOB' THEN     (IF (cs.name='binary',NULL, coll.name))  WHEN 'MYSQL_TYPE_BLOB' THEN (IF (cs.name='binary',NULL, coll.name))  WHEN 'MYSQL_TYPE_VECTOR' THEN (IF (cs.name='binary',NULL, coll.name))  WHEN 'MYSQL_TYPE_LONG_BLOB' THEN (IF (cs.name='binary',NULL, coll.name))  WHEN 'MYSQL_TYPE_ENUM' THEN (IF (cs.name='binary',NULL, coll.name))  WHEN 'MYSQL_TYPE_SET' THEN (IF (cs.name='binary',NULL, coll.name))  ELSE NULL END AS COLLATION_NAME,
  col.column_type_utf8 AS COLUMN_TYPE,
  col.column_key AS COLUMN_KEY,
  INTERNAL_GET_DD_COLUMN_EXTRA(ISNULL(col.generation_expression_utf8),  col.is_virtual, col.is_auto_increment, col.update_option,   IF(LENGTH(col.default_option), TRUE, FALSE), col.options,   col.hidden, tbl.type) AS EXTRA,
  GET_DD_COLUMN_PRIVILEGES(sch.name, tbl.name, col.name) AS PRIVILEGES,
  IFNULL(col.comment, '') AS COLUMN_COMMENT,
  IFNULL(col.generation_expression_utf8, '') AS GENERATION_EXPRESSION,
  col.srs_id AS SRS_ID
FROM mysql.columns col
  JOIN mysql.tables tbl ON col.table_id=tbl.id
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN mysql.collations coll ON col.collation_id=coll.id
  JOIN mysql.character_sets cs ON coll.character_set_id= cs.id
WHERE INTERNAL_GET_VIEW_WARNING_OR_ERROR(sch.name,tbl.name, tbl.type, tbl.options)
  AND CAN_ACCESS_COLUMN(sch.name, tbl.name, col.name)
  AND IS_VISIBLE_DD_OBJECT(tbl.hidden, col.hidden NOT IN ('Visible', 'User'), col.options)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.COLUMNS_EXTENSIONS AS SELECT
  cat.name{fs} AS TABLE_CATALOG,
  sch.name{fs} AS TABLE_SCHEMA,
  tbl.name{fs} AS TABLE_NAME,
  col.name COLLATE utf8mb3_tolower_ci AS COLUMN_NAME,
  col.engine_attribute AS ENGINE_ATTRIBUTE,
  col.secondary_engine_attribute AS SECONDARY_ENGINE_ATTRIBUTE
FROM mysql.columns col
  JOIN mysql.tables tbl ON col.table_id=tbl.id
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
WHERE INTERNAL_GET_VIEW_WARNING_OR_ERROR(sch.name,tbl.name, tbl.type, tbl.options)
  AND CAN_ACCESS_COLUMN(sch.name, tbl.name, col.name)
  AND IS_VISIBLE_DD_OBJECT(tbl.hidden, col.hidden NOT IN ('Visible', 'User'), col.options)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.ENABLED_ROLES AS SELECT
  ROLE_NAME AS ROLE_NAME,
  ROLE_HOST AS ROLE_HOST,
   (SELECT IF(COUNT(*), 'YES', 'NO')    FROM mysql.default_roles    WHERE DEFAULT_ROLE_USER = ROLE_NAME AND          CONVERT(DEFAULT_ROLE_HOST using utf8mb4) = ROLE_HOST AND          USER = INTERNAL_GET_USERNAME() AND          CONVERT(HOST using utf8mb4) = INTERNAL_GET_HOSTNAME())  AS IS_DEFAULT,
  IF(INTERNAL_IS_MANDATORY_ROLE(ROLE_NAME, ROLE_HOST), 'YES', 'NO')  AS IS_MANDATORY
FROM JSON_TABLE(INTERNAL_GET_ENABLED_ROLE_JSON(), '$[*]' COLUMNS ( ROLE_NAME VARCHAR(255) CHARSET utf8mb4 PATH '$.ROLE_NAME',  ROLE_HOST VARCHAR(255) CHARSET utf8mb4 PATH '$.ROLE_HOST')  ) current_user_enabled_roles

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.EVENTS AS SELECT
  cat.name{fs} AS EVENT_CATALOG,
  sch.name{fs} AS EVENT_SCHEMA,
  evt.name AS EVENT_NAME,
  evt.definer AS DEFINER,
  evt.time_zone AS TIME_ZONE,
  'SQL' AS EVENT_BODY,
  evt.definition_utf8 AS EVENT_DEFINITION,
  IF (ISNULL(evt.interval_value),'ONE TIME','RECURRING') AS EVENT_TYPE,
  CONVERT_TZ(evt.execute_at,'+00:00', evt.time_zone) AS EXECUTE_AT,
  CONVERT_INTERVAL_TO_USER_INTERVAL(evt.interval_value,evt.interval_field) AS INTERVAL_VALUE,
  evt.interval_field AS INTERVAL_FIELD,
  evt.sql_mode AS SQL_MODE,
  CONVERT_TZ(evt.starts,'+00:00', evt.time_zone) AS STARTS,
  CONVERT_TZ(evt.ends,'+00:00', evt.time_zone) AS ENDS,
  IF(evt.status = 'REPLICA_SIDE_DISABLED' AND INTERNAL_USE_TERMINOLOGY_PREVIOUS(), 'SLAVESIDE_DISABLED', evt.status) AS STATUS,
  IF (evt.on_completion='DROP', 'NOT PRESERVE', 'PRESERVE') AS ON_COMPLETION,
  evt.created AS CREATED,
  evt.last_altered AS LAST_ALTERED,
  CONVERT_TZ(evt.last_executed,'+00:00', evt.time_zone) AS LAST_EXECUTED,
  evt.comment AS EVENT_COMMENT,
  evt.originator AS ORIGINATOR,
  cs_client.name AS CHARACTER_SET_CLIENT,
  coll_conn.name AS COLLATION_CONNECTION,
  coll_db.name AS DATABASE_COLLATION
FROM mysql.events evt
  JOIN mysql.schemata sch ON evt.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN mysql.collations coll_client ON coll_client.id=evt.client_collation_id
  JOIN mysql.character_sets cs_client ON cs_client.id=coll_client.character_set_id
  JOIN mysql.collations coll_conn ON coll_conn.id=evt.connection_collation_id
  JOIN mysql.collations coll_db ON coll_db.id=evt.schema_collation_id
WHERE CAN_ACCESS_EVENT(sch.name)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.FILES AS SELECT
  INTERNAL_TABLESPACE_ID(ts.name, tsf.file_name, ts.engine, ts.se_private_data) AS FILE_ID,
  REPLACE(IF( INSTR('./', LEFT(tsf.file_name,1)) = 0 AND             SUBSTRING(tsf.file_name,2,1) != ':', CONCAT('./', tsf.file_name), tsf.file_name), '\\', '/') AS FILE_NAME,
  INTERNAL_TABLESPACE_TYPE(ts.name, tsf.file_name, ts.engine, ts.se_private_data) AS FILE_TYPE,
  ts.name AS TABLESPACE_NAME,
  '' AS TABLE_CATALOG,
  NULL AS TABLE_SCHEMA,
  NULL AS TABLE_NAME,
  INTERNAL_TABLESPACE_LOGFILE_GROUP_NAME(ts.name,tsf.file_name, ts.engine, ts.se_private_data) AS LOGFILE_GROUP_NAME,
  INTERNAL_TABLESPACE_LOGFILE_GROUP_NUMBER(ts.name,tsf.file_name, ts.engine, ts.se_private_data) AS LOGFILE_GROUP_NUMBER,
  ts.engine AS ENGINE,
  NULL AS FULLTEXT_KEYS,
  NULL AS DELETED_ROWS,
  NULL AS UPDATE_COUNT,
  INTERNAL_TABLESPACE_FREE_EXTENTS(ts.name, tsf.file_name, ts.engine, ts.se_private_data) AS FREE_EXTENTS,
  INTERNAL_TABLESPACE_TOTAL_EXTENTS(ts.name, tsf.file_name, ts.engine, ts.se_private_data) AS TOTAL_EXTENTS,
  INTERNAL_TABLESPACE_EXTENT_SIZE(ts.name, tsf.file_name, ts.engine, ts.se_private_data) AS EXTENT_SIZE,
  INTERNAL_TABLESPACE_INITIAL_SIZE(ts.name, tsf.file_name, ts.engine, ts.se_private_data) AS INITIAL_SIZE,
  INTERNAL_TABLESPACE_MAXIMUM_SIZE(ts.name, tsf.file_name, ts.engine, ts.se_private_data) AS MAXIMUM_SIZE,
  INTERNAL_TABLESPACE_AUTOEXTEND_SIZE(ts.name, tsf.file_name, ts.engine, ts.se_private_data) AS AUTOEXTEND_SIZE,
  NULL AS CREATION_TIME,
  NULL AS LAST_UPDATE_TIME,
  NULL AS LAST_ACCESS_TIME,
  NULL AS RECOVER_TIME,
  NULL AS TRANSACTION_COUNTER,
  INTERNAL_TABLESPACE_VERSION(ts.name,tsf.file_name, ts.engine, ts.se_private_data) AS VERSION,
  INTERNAL_TABLESPACE_ROW_FORMAT(ts.name,tsf.file_name, ts.engine, ts.se_private_data) AS ROW_FORMAT,
  NULL AS TABLE_ROWS,
  NULL AS AVG_ROW_LENGTH,
  NULL AS DATA_LENGTH,
  NULL AS MAX_DATA_LENGTH,
  NULL AS INDEX_LENGTH,
  INTERNAL_TABLESPACE_DATA_FREE(ts.name, tsf.file_name, ts.engine, ts.se_private_data) AS DATA_FREE,
  NULL AS CREATE_TIME,
  NULL AS UPDATE_TIME,
  NULL AS CHECK_TIME,
  NULL AS CHECKSUM,
  INTERNAL_TABLESPACE_STATUS(ts.name, tsf.file_name, ts.engine, ts.se_private_data) AS STATUS,
  INTERNAL_TABLESPACE_EXTRA(ts.name, tsf.file_name, ts.engine, ts.se_private_data) AS EXTRA
FROM mysql.tablespaces ts
  JOIN mysql.tablespace_files tsf ON ts.id=tsf.tablespace_id

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.INNODB_DATAFILES AS SELECT
  GET_DD_TABLESPACE_PRIVATE_DATA(ts.se_private_data, 'id') AS SPACE,
  ts_files.file_name AS PATH
FROM mysql.tablespace_files ts_files
  JOIN mysql.tablespaces ts ON ts.id=ts_files.tablespace_id
WHERE ts.se_private_data IS NOT NULL
  AND ts.engine='InnoDB'
  AND ts.name<>'mysql'
  AND ts.name<>'innodb_temporary'

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.INNODB_FIELDS AS SELECT
  GET_DD_INDEX_PRIVATE_DATA(idx.se_private_data, 'id') AS INDEX_ID,
  col.name AS NAME,
  fld.ordinal_position - 1 AS POS
FROM mysql.index_column_usage fld
  JOIN mysql.columns col ON fld.column_id=col.id
  JOIN mysql.indexes idx ON fld.index_id=idx.id
  JOIN mysql.tables tbl ON tbl.id=idx.table_id
WHERE NOT tbl.type = 'VIEW'
  AND tbl.hidden = 'Visible'
  AND NOT fld.hidden
  AND tbl.se_private_id IS NOT NULL
  AND tbl.engine='INNODB'

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.INNODB_FOREIGN AS SELECT
  CONCAT(sch.name, '/', fk.name){fs} AS ID,
  CONCAT(sch.name, '/', tbl.name) AS FOR_NAME,
  CONCAT(fk.referenced_table_schema, '/', fk.referenced_table_name) AS REF_NAME,
  COUNT(*) AS N_COLS,
  IF(fk.delete_rule='CASCADE',1,0)|IF(fk.delete_rule='SET NULL',2,0)|IF(fk.update_rule='CASCADE',4,0)|IF(fk.update_rule='SET NULL',8,0)|IF(fk.delete_rule='NO ACTION',16,0)|IF(fk.update_rule='NO ACTION',32,0) AS TYPE
FROM mysql.foreign_keys fk
  JOIN mysql.tables tbl ON fk.table_id=tbl.id
  JOIN mysql.schemata sch ON fk.schema_id=sch.id
  JOIN mysql.foreign_key_column_usage col ON fk.id=col.foreign_key_id
WHERE NOT tbl.type = 'VIEW'
  AND tbl.hidden = 'Visible'
  AND tbl.se_private_id IS NOT NULL
  AND tbl.engine='INNODB'
  GROUP BY fk.id

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.INNODB_FOREIGN_COLS AS SELECT
  CONCAT(sch.name, '/', fk.name){fs} AS ID,
  col.name AS FOR_COL_NAME,
  referenced_column_name AS REF_COL_NAME,
  fk_col.ordinal_position AS POS
FROM mysql.foreign_key_column_usage fk_col
  JOIN mysql.foreign_keys fk ON fk.id=fk_col.foreign_key_id
  JOIN mysql.tables tbl ON fk.table_id=tbl.id
  JOIN mysql.schemata sch ON fk.schema_id=sch.id
  JOIN mysql.columns col ON tbl.id=col.table_id AND fk_col.column_id=col.id
WHERE NOT tbl.type = 'VIEW'
  AND tbl.hidden = 'Visible'
  AND tbl.se_private_id IS NOT NULL
  AND tbl.engine='INNODB'

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.INNODB_TABLESPACES_BRIEF AS SELECT
  GET_DD_TABLESPACE_PRIVATE_DATA(ts.se_private_data, 'id') AS SPACE,
  ts.name AS NAME,
  ts_files.file_name AS PATH,
  GET_DD_TABLESPACE_PRIVATE_DATA(ts.se_private_data, 'flags') AS FLAG,
  IF(GET_DD_TABLESPACE_PRIVATE_DATA(ts.se_private_data, 'id')=0, 'System',    IF((GET_DD_TABLESPACE_PRIVATE_DATA(ts.se_private_data,                                       'flags')&2048)>>11 != 0,       'General', 'Single')) AS SPACE_TYPE
FROM mysql.tablespace_files ts_files
  JOIN mysql.tablespaces ts ON ts.id=ts_files.tablespace_id
WHERE ts.se_private_data IS NOT NULL
  AND ts.engine='InnoDB'
  AND ts.name<>'mysql'
  AND ts.name<>'innodb_temporary'

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.JSON_DUALITY_VIEW_COLUMNS AS SELECT
  cat.name{fs} AS TABLE_CATALOG,
  sch.name{fs} AS TABLE_SCHEMA,
  tbl.name{fs} AS TABLE_NAME,
  columns.referenced_table_catalog{fs_utf8mb4} AS REFERENCED_TABLE_CATALOG,
  columns.referenced_table_schema{fs_utf8mb4} AS REFERENCED_TABLE_SCHEMA,
  columns.referenced_table_name{fs_utf8mb4} AS REFERENCED_TABLE_NAME,
  columns.is_root_table AS IS_ROOT_TABLE,
  columns.referenced_table_id AS REFERENCED_TABLE_ID,
  columns.referenced_column_name AS REFERENCED_COLUMN_NAME,
  columns.json_key_name AS JSON_KEY_NAME,
  columns.allow_insert AS ALLOW_INSERT,
  columns.allow_update AS ALLOW_UPDATE,
  columns.allow_delete AS ALLOW_DELETE,
  columns.read_only AS READ_ONLY
FROM mysql.tables tbl
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN JSON_TABLE(GET_JDV_PROPERTY_KEY_VALUE(sch.name, tbl.name, GET_DD_PROPERTY_KEY_VALUE(tbl.options, 'view_valid'), 'JSON_DUALITY_VIEW_COLUMNS'), '$.entries[*]'   COLUMNS (     referenced_table_id INT PATH '$.referenced_table_id',     referenced_table_catalog VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.referenced_table_catalog',     referenced_table_schema VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.referenced_table_schema',     referenced_table_name VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.referenced_table_name',     is_root_table TINYINT PATH '$.is_root_table',     referenced_column_name VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.referenced_column_name',     json_key_name VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.json_key_name',     allow_insert TINYINT PATH '$.allow_insert',     allow_update TINYINT PATH '$.allow_update',     allow_delete TINYINT PATH '$.allow_delete',     read_only TINYINT PATH '$.read_only'   ) ) AS columns
WHERE CAN_ACCESS_VIEW(sch.name, tbl.name, tbl.view_definer, tbl.options)
  AND CAN_ACCESS_COLUMN(columns.referenced_table_schema, columns.referenced_table_name, columns.referenced_column_name)
  AND tbl.type = 'VIEW'
  AND GET_DD_PROPERTY_KEY_VALUE(tbl.options, 'view_type') = 'JSON_DUALITY'

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.JSON_DUALITY_VIEW_LINKS AS SELECT
  cat.name{fs} AS TABLE_CATALOG,
  sch.name{fs} AS TABLE_SCHEMA,
  tbl.name{fs} AS TABLE_NAME,
  links.parent_table_catalog{fs_utf8mb4} AS PARENT_TABLE_CATALOG,
  links.parent_table_schema{fs_utf8mb4} AS PARENT_TABLE_SCHEMA,
  links.parent_table_name{fs_utf8mb4} AS PARENT_TABLE_NAME,
  links.child_table_catalog{fs_utf8mb4} AS CHILD_TABLE_CATALOG,
  links.child_table_schema{fs_utf8mb4} AS CHILD_TABLE_SCHEMA,
  links.child_table_name{fs_utf8mb4} AS CHILD_TABLE_NAME,
  links.parent_column_name COLLATE utf8mb4_0900_ai_ci AS PARENT_COLUMN_NAME,
  links.child_column_name COLLATE utf8mb4_0900_ai_ci AS CHILD_COLUMN_NAME,
  links.join_type AS JOIN_TYPE,
  links.json_key_name AS JSON_KEY_NAME
FROM mysql.tables tbl
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN JSON_TABLE(GET_JDV_PROPERTY_KEY_VALUE(sch.name, tbl.name, GET_DD_PROPERTY_KEY_VALUE(tbl.options, 'view_valid'), 'JSON_DUALITY_VIEW_LINKS'), '$.entries[*]'   COLUMNS (     parent_table_catalog VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.parent_table_catalog',     parent_table_schema VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.parent_table_schema',     parent_table_name VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.parent_table_name',     parent_column_name VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.parent_column_name',     child_table_catalog VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.child_table_catalog',     child_table_schema VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.child_table_schema',     child_table_name VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.child_table_name',     child_column_name VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.child_column_name',     join_type VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.join_type',     json_key_name VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.json_key_name'  ) ) AS links
WHERE CAN_ACCESS_VIEW(sch.name, tbl.name, tbl.view_definer, tbl.options)
  AND CAN_ACCESS_COLUMN(links.parent_table_schema, links.parent_table_name, links.parent_column_name)
  AND CAN_ACCESS_COLUMN(links.child_table_schema, links.child_table_name, links.child_column_name)
  AND tbl.type = 'VIEW'
  AND GET_DD_PROPERTY_KEY_VALUE(tbl.options, 'view_type') = 'JSON_DUALITY'

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.JSON_DUALITY_VIEW_TABLES AS SELECT
  cat.name{fs} AS TABLE_CATALOG,
  sch.name{fs} AS TABLE_SCHEMA,
  tbl.name{fs} AS TABLE_NAME,
  tables.referenced_table_catalog{fs_utf8mb4} AS REFERENCED_TABLE_CATALOG,
  tables.referenced_table_schema{fs_utf8mb4} AS REFERENCED_TABLE_SCHEMA,
  tables.referenced_table_name{fs_utf8mb4} AS REFERENCED_TABLE_NAME,
  tables.where_clause AS WHERE_CLAUSE,
  tables.allow_insert AS ALLOW_INSERT,
  tables.allow_update AS ALLOW_UPDATE,
  tables.allow_delete AS ALLOW_DELETE,
  tables.read_only AS READ_ONLY,
  tables.is_root_table AS IS_ROOT_TABLE,
  tables.referenced_table_id AS REFERENCED_TABLE_ID,
  tables.referenced_table_parent_id AS REFERENCED_TABLE_PARENT_ID,
  tables.referenced_table_parent_relationship AS REFERENCED_TABLE_PARENT_RELATIONSHIP
FROM mysql.tables tbl
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN JSON_TABLE(GET_JDV_PROPERTY_KEY_VALUE(sch.name, tbl.name, GET_DD_PROPERTY_KEY_VALUE(tbl.options, 'view_valid'), 'JSON_DUALITY_VIEW_TABLES'), '$.entries[*]'   COLUMNS (     referenced_table_id INT PATH '$.referenced_table_id',     referenced_table_parent_id INT PATH '$.referenced_table_parent_id',     referenced_table_parent_relationship VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.referenced_table_parent_relationship',     referenced_table_catalog VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.referenced_table_catalog',     referenced_table_schema VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.referenced_table_schema',     referenced_table_name VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.referenced_table_name',     where_clause VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.where_clause',     is_root_table TINYINT PATH '$.is_root_table',     allow_insert TINYINT PATH '$.allow_insert',     allow_update TINYINT PATH '$.allow_update',     allow_delete TINYINT PATH '$.allow_delete',     read_only TINYINT PATH '$.read_only'   ) ) AS tables
WHERE CAN_ACCESS_VIEW(sch.name, tbl.name, tbl.view_definer, tbl.options)
  AND CAN_ACCESS_TABLE(tables.referenced_table_schema, tables.referenced_table_name)
  AND tbl.type = 'VIEW'
  AND GET_DD_PROPERTY_KEY_VALUE(tbl.options, 'view_type') = 'JSON_DUALITY'

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.JSON_DUALITY_VIEWS AS SELECT
  cat.name{fs} AS TABLE_CATALOG,
  sch.name{fs} AS TABLE_SCHEMA,
  tbl.name{fs} AS TABLE_NAME,
  tbl.view_definer AS DEFINER,
  IF (tbl.view_security_type='DEFAULT', 'DEFINER', tbl.view_security_type) AS SECURITY_TYPE,
  col.name AS JSON_COLUMN_NAME,
  IF(CAN_ACCESS_TABLE(views.root_table_schema, views.root_table_name) AND CAN_ACCESS_VIEW(sch.name, tbl.name, tbl.view_definer, tbl.options), views.root_table_catalog, ''){fs_utf8mb4} AS ROOT_TABLE_CATALOG,
  IF(CAN_ACCESS_TABLE(views.root_table_schema, views.root_table_name) AND CAN_ACCESS_VIEW(sch.name, tbl.name, tbl.view_definer, tbl.options), views.root_table_schema, ''){fs_utf8mb4} AS ROOT_TABLE_SCHEMA,
  IF(CAN_ACCESS_TABLE(views.root_table_schema, views.root_table_name) AND CAN_ACCESS_VIEW(sch.name, tbl.name, tbl.view_definer, tbl.options), views.root_table_name, ''){fs_utf8mb4} AS ROOT_TABLE_NAME,
  IF(CAN_ACCESS_TABLE(views.root_table_schema, views.root_table_name) AND CAN_ACCESS_VIEW(sch.name, tbl.name, tbl.view_definer, tbl.options), views.allow_insert, '') AS ALLOW_INSERT,
  IF(CAN_ACCESS_TABLE(views.root_table_schema, views.root_table_name) AND CAN_ACCESS_VIEW(sch.name, tbl.name, tbl.view_definer, tbl.options), views.allow_update, '') AS ALLOW_UPDATE,
  IF(CAN_ACCESS_TABLE(views.root_table_schema, views.root_table_name) AND CAN_ACCESS_VIEW(sch.name, tbl.name, tbl.view_definer, tbl.options), views.allow_delete, '') AS ALLOW_DELETE,
  IF(CAN_ACCESS_TABLE(views.root_table_schema, views.root_table_name) AND CAN_ACCESS_VIEW(sch.name, tbl.name, tbl.view_definer, tbl.options), views.read_only, '') AS READ_ONLY,
  IF (GET_DD_PROPERTY_KEY_VALUE(tbl.options, 'view_valid')=TRUE, 'valid', 'invalid') AS STATUS
FROM mysql.columns col
  JOIN mysql.tables tbl ON col.table_id=tbl.id
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN JSON_TABLE(GET_JDV_PROPERTY_KEY_VALUE(sch.name, tbl.name, GET_DD_PROPERTY_KEY_VALUE(tbl.options, 'view_valid'), 'JSON_DUALITY_VIEWS'), '$.entries[*]'   COLUMNS (     root_table_catalog VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.root_table_catalog',     root_table_schema VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.root_table_schema',     root_table_name VARCHAR(64) CHARACTER SET utf8mb4 PATH '$.root_table_name',     allow_insert TINYINT PATH '$.allow_insert',     allow_update TINYINT PATH '$.allow_update',     allow_delete TINYINT PATH '$.allow_delete',     read_only TINYINT PATH '$.read_only'   ) ) AS views
WHERE CAN_ACCESS_TABLE(sch.name, tbl.name)
  AND tbl.type = 'VIEW'
  AND GET_DD_PROPERTY_KEY_VALUE(tbl.options, 'view_type') = 'JSON_DUALITY'

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.KEY_COLUMN_USAGE AS SELECT
  cat.name{fs} AS CONSTRAINT_CATALOG,
  sch.name{fs} AS CONSTRAINT_SCHEMA,
  constraints.CONSTRAINT_NAME AS CONSTRAINT_NAME,
  cat.name{fs} AS TABLE_CATALOG,
  sch.name{fs} AS TABLE_SCHEMA,
  tbl.name{fs} AS TABLE_NAME,
  col.name COLLATE utf8mb3_tolower_ci AS COLUMN_NAME,
  constraints.ordinal_position AS ORDINAL_POSITION,
  constraints.POSITION_IN_UNIQUE_CONSTRAINT AS POSITION_IN_UNIQUE_CONSTRAINT,
  constraints.REFERENCED_TABLE_SCHEMA AS REFERENCED_TABLE_SCHEMA,
  constraints.REFERENCED_TABLE_NAME AS REFERENCED_TABLE_NAME,
  constraints.REFERENCED_COLUMN_NAME AS REFERENCED_COLUMN_NAME
FROM mysql.tables tbl
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  , LATERAL (SELECT    idx.name AS CONSTRAINT_NAME,    icu.ordinal_position AS ORDINAL_POSITION,    NULL AS POSITION_IN_UNIQUE_CONSTRAINT,    NULL AS REFERENCED_TABLE_SCHEMA,    NULL AS REFERENCED_TABLE_NAME,    NULL AS REFERENCED_COLUMN_NAME,    icu.column_id,    idx.hidden OR icu.hidden AS HIDDEN    FROM mysql.indexes idx    JOIN mysql.index_column_usage icu ON icu.index_id = idx.id    WHERE idx.table_id = tbl.id      AND idx.type IN ('PRIMARY', 'UNIQUE')  UNION ALL SELECT    fk.name COLLATE utf8mb3_tolower_ci AS CONSTRAINT_NAME,    fkcu.ordinal_position AS ORDINAL_POSITION,    fkcu.ordinal_position AS POSITION_IN_UNIQUE_CONSTRAINT,    fk.referenced_table_schema AS REFERENCED_TABLE_SCHEMA,    fk.referenced_table_name AS REFERENCED_TABLE_NAME,    fkcu.referenced_column_name AS REFERENCED_COLUMN_NAME,    fkcu.column_id,    FALSE AS HIDDEN    FROM mysql.foreign_keys fk    JOIN mysql.foreign_key_column_usage fkcu ON fkcu.foreign_key_id = fk.id    WHERE fk.table_id = tbl.id) constraints
  JOIN mysql.columns col ON constraints.COLUMN_ID=col.id
WHERE CAN_ACCESS_COLUMN(sch.name, tbl.name, col.name)
  AND IS_VISIBLE_DD_OBJECT(tbl.hidden, col.hidden NOT IN ('Visible', 'User') OR constraints.HIDDEN, col.options)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.KEYWORDS AS SELECT
  j.word AS WORD,
  j.reserved AS RESERVED
FROM JSON_TABLE('[["ABSENT",0],["ACCESSIBLE",1],["ACCOUNT",0],["ACTION",0],["ACTIVE",0],["ADD",1],["ADMIN",0],["AFTER",0],["AGAINST",0],["AGGREGATE",0],["ALGORITHM",0],["ALL",1],["ALLOW_MISSING_FILES",0],["ALTER",1],["ALWAYS",0],["ANALYZE",1],["AND",1],["ANY",0],["ARRAY",0],["AS",1],["ASC",1],["ASCII",0],["ASENSITIVE",1],["ASSIGN_GTIDS_TO_ANONYMOUS_TRANSACTIONS",0],["AT",0],["ATTRIBUTE",0],["AUTHENTICATION",0],["AUTO",0],["AUTOEXTEND_SIZE",0],["AUTO_INCREMENT",0],["AUTO_REFRESH",0],["AUTO_REFRESH_SOURCE",0],["AVG",0],["AVG_ROW_LENGTH",0],["BACKUP",0],["BEFORE",1],["BEGIN",0],["BERNOULLI",0],["BETWEEN",1],["BIGINT",1],["BINARY",1],["BINLOG",0],["BIT",0],["BLOB",1],["BLOCK",0],["BOOL",0],["BOOLEAN",0],["BOTH",1],["BTREE",0],["BUCKETS",0],["BULK",0],["BY",1],["BYTE",0],["CACHE",0],["CALL",1],["CASCADE",1],["CASCADED",0],["CASE",1],["CATALOG_NAME",0],["CHAIN",0],["CHALLENGE_RESPONSE",0],["CHANGE",1],["CHANGED",0],["CHANNEL",0],["CHAR",1],["CHARACTER",1],["CHARSET",0],["CHECK",1],["CHECKSUM",0],["CIPHER",0],["CLASS_ORIGIN",0],["CLIENT",0],["CLONE",0],["CLOSE",0],["COALESCE",0],["CODE",0],["COLLATE",1],["COLLATION",0],["COLUMN",1],["COLUMNS",0],["COLUMN_FORMAT",0],["COLUMN_NAME",0],["COMMENT",0],["COMMIT",0],["COMMITTED",0],["COMPACT",0],["COMPLETION",0],["COMPONENT",0],["COMPRESSED",0],["COMPRESSION",0],["CONCURRENT",0],["CONDITION",1],["CONNECTION",0],["CONSISTENT",0],["CONSTRAINT",1],["CONSTRAINT_CATALOG",0],["CONSTRAINT_NAME",0],["CONSTRAINT_SCHEMA",0],["CONTAINS",0],["CONTEXT",0],["CONTINUE",1],["CONVERT",1],["CPU",0],["CREATE",1],["CROSS",1],["CUBE",1],["CUME_DIST",1],["CURRENT",0],["CURRENT_DATE",1],["CURRENT_TIME",1],["CURRENT_TIMESTAMP",1],["CURRENT_USER",1],["CURSOR",1],["CURSOR_NAME",0],["DATA",0],["DATABASE",1],["DATABASES",1],["DATAFILE",0],["DATE",0],["DATETIME",0],["DAY",0],["DAY_HOUR",1],["DAY_MICROSECOND",1],["DAY_MINUTE",1],["DAY_SECOND",1],["DEALLOCATE",0],["DEC",1],["DECIMAL",1],["DECLARE",1],["DEFAULT",1],["DEFAULT_AUTH",0],["DEFINER",0],["DEFINITION",0],["DELAYED",1],["DELAY_KEY_WRITE",0],["DELETE",1],["DENSE_RANK",1],["DESC",1],["DESCRIBE",1],["DESCRIPTION",0],["DETERMINISTIC",1],["DIAGNOSTICS",0],["DIRECTORY",0],["DISABLE",0],["DISCARD",0],["DISK",0],["DISTINCT",1],["DISTINCTROW",1],["DIV",1],["DO",0],["DOUBLE",1],["DROP",1],["DUAL",1],["DUALITY",0],["DUMPFILE",0],["DUPLICATE",0],["DYNAMIC",0],["EACH",1],["ELSE",1],["ELSEIF",1],["EMPTY",1],["ENABLE",0],["ENCLOSED",1],["ENCRYPTION",0],["END",0],["ENDS",0],["ENFORCED",0],["ENGINE",0],["ENGINES",0],["ENGINE_ATTRIBUTE",0],["ENUM",0],["ERROR",0],["ERRORS",0],["ESCAPE",0],["ESCAPED",1],["EVENT",0],["EVENTS",0],["EVERY",0],["EXCEPT",1],["EXCHANGE",0],["EXCLUDE",0],["EXECUTE",0],["EXISTS",1],["EXIT",1],["EXPANSION",0],["EXPIRE",0],["EXPLAIN",1],["EXPORT",0],["EXTENDED",0],["EXTENT_SIZE",0],["EXTERNAL",1],["EXTERNAL_FORMAT",0],["FACTOR",0],["FAILED_LOGIN_ATTEMPTS",0],["FALSE",1],["FAST",0],["FAULTS",0],["FETCH",1],["FIELDS",0],["FILE",0],["FILES",0],["FILE_BLOCK_SIZE",0],["FILE_FORMAT",0],["FILE_NAME",0],["FILE_PATTERN",0],["FILE_PREFIX",0],["FILTER",0],["FINISH",0],["FIRST",0],["FIRST_VALUE",1],["FIXED",0],["FLOAT",1],["FLOAT4",1],["FLOAT8",1],["FLUSH",0],["FOLLOWING",0],["FOLLOWS",0],["FOR",1],["FORCE",1],["FOREIGN",1],["FORMAT",0],["FOUND",0],["FROM",1],["FULL",0],["FULLTEXT",1],["FUNCTION",1],["GENERAL",0],["GENERATE",0],["GENERATED",1],["GEOMCOLLECTION",0],["GEOMETRY",0],["GEOMETRYCOLLECTION",0],["GET",1],["GET_FORMAT",0],["GET_SOURCE_PUBLIC_KEY",0],["GLOBAL",0],["GRANT",1],["GRANTS",0],["GROUP",1],["GROUPING",1],["GROUPS",1],["GROUP_REPLICATION",0],["GTIDS",0],["GTID_ONLY",0],["GUIDED",0],["HANDLER",0],["HASH",0],["HAVING",1],["HEADER",0],["HELP",0],["HIGH_PRIORITY",1],["HISTOGRAM",0],["HISTORY",0],["HOST",0],["HOSTS",0],["HOUR",0],["HOUR_MICROSECOND",1],["HOUR_MINUTE",1],["HOUR_SECOND",1],["IDENTIFIED",0],["IF",1],["IGNORE",1],["IGNORE_SERVER_IDS",0],["IMPORT",0],["IN",1],["INACTIVE",0],["INDEX",1],["INDEXES",0],["INFILE",1],["INITIAL",0],["INITIAL_SIZE",0],["INITIATE",0],["INNER",1],["INOUT",1],["INSENSITIVE",1],["INSERT",1],["INSERT_METHOD",0],["INSTALL",0],["INSTANCE",0],["INT",1],["INT1",1],["INT2",1],["INT3",1],["INT4",1],["INT8",1],["INTEGER",1],["INTERSECT",1],["INTERVAL",1],["INTO",1],["INVISIBLE",0],["INVOKER",0],["IO",0],["IO_AFTER_GTIDS",1],["IO_BEFORE_GTIDS",1],["IO_THREAD",0],["IPC",0],["IS",1],["ISOLATION",0],["ISSUER",0],["ITERATE",1],["JOIN",1],["JSON",0],["JSON_TABLE",1],["JSON_VALUE",0],["KEY",1],["KEYRING",0],["KEYS",1],["KEY_BLOCK_SIZE",0],["KILL",1],["LAG",1],["LANGUAGE",0],["LAST",0],["LAST_VALUE",1],["LATERAL",1],["LEAD",1],["LEADING",1],["LEAVE",1],["LEAVES",0],["LEFT",1],["LESS",0],["LEVEL",0],["LIBRARY",1],["LIKE",1],["LIMIT",1],["LINEAR",1],["LINES",1],["LINESTRING",0],["LIST",0],["LOAD",1],["LOCAL",0],["LOCALTIME",1],["LOCALTIMESTAMP",1],["LOCK",1],["LOCKED",0],["LOCKS",0],["LOG",0],["LOGFILE",0],["LOGS",0],["LONG",1],["LONGBLOB",1],["LONGTEXT",1],["LOOP",1],["LOW_PRIORITY",1],["MANUAL",0],["MASKING",0],["MASTER",0],["MATCH",1],["MATERIALIZED",0],["MAXVALUE",1],["MAX_CONNECTIONS_PER_HOUR",0],["MAX_QUERIES_PER_HOUR",0],["MAX_ROWS",0],["MAX_SIZE",0],["MAX_UPDATES_PER_HOUR",0],["MAX_USER_CONNECTIONS",0],["MEDIUM",0],["MEDIUMBLOB",1],["MEDIUMINT",1],["MEDIUMTEXT",1],["MEMBER",0],["MEMORY",0],["MERGE",0],["MESSAGE_TEXT",0],["MICROSECOND",0],["MIDDLEINT",1],["MIGRATE",0],["MINUTE",0],["MINUTE_MICROSECOND",1],["MINUTE_SECOND",1],["MIN_ROWS",0],["MOD",1],["MODE",0],["MODIFIES",1],["MODIFY",0],["MONTH",0],["MULTILINESTRING",0],["MULTIPOINT",0],["MULTIPOLYGON",0],["MUTEX",0],["MYSQL_ERRNO",0],["NAME",0],["NAMES",0],["NATIONAL",0],["NATURAL",1],["NCHAR",0],["NDB",0],["NDBCLUSTER",0],["NESTED",0],["NETWORK_NAMESPACE",0],["NEVER",0],["NEW",0],["NEXT",0],["NO",0],["NODEGROUP",0],["NONE",0],["NOT",1],["NOWAIT",0],["NO_WAIT",0],["NO_WRITE_TO_BINLOG",1],["NTH_VALUE",1],["NTILE",1],["NULL",1],["NULLS",0],["NUMBER",0],["NUMERIC",1],["NVARCHAR",0],["OF",1],["OFF",0],["OFFSET",0],["OJ",0],["OLD",0],["ON",1],["ONE",0],["ONLY",0],["OPEN",0],["OPTIMIZE",1],["OPTIMIZER_COSTS",1],["OPTION",1],["OPTIONAL",0],["OPTIONALLY",1],["OPTIONS",0],["OR",1],["ORDER",1],["ORDINALITY",0],["ORGANIZATION",0],["OTHERS",0],["OUT",1],["OUTER",1],["OUTFILE",1],["OVER",1],["OWNER",0],["PACK_KEYS",0],["PAGE",0],["PARALLEL",0],["PARAMETERS",0],["PARSER",0],["PARSE_TREE",0],["PARTIAL",0],["PARTITION",1],["PARTITIONING",0],["PARTITIONS",0],["PASSWORD",0],["PASSWORD_LOCK_TIME",0],["PATH",0],["PERCENT_RANK",1],["PERSIST",0],["PERSIST_ONLY",0],["PHASE",0],["PLUGIN",0],["PLUGINS",0],["PLUGIN_DIR",0],["POINT",0],["POLICY",0],["POLYGON",0],["PORT",0],["PRECEDES",0],["PRECEDING",0],["PRECISION",1],["PREPARE",0],["PRESERVE",0],["PREV",0],["PRIMARY",1],["PRIVILEGES",0],["PRIVILEGE_CHECKS_USER",0],["PROCEDURE",1],["PROCESS",0],["PROCESSLIST",0],["PROFILE",0],["PROFILES",0],["PROXY",0],["PURGE",1],["QUALIFY",1],["QUARTER",0],["QUERY",0],["QUICK",0],["RANDOM",0],["RANGE",1],["RANK",1],["READ",1],["READS",1],["READ_ONLY",0],["READ_WRITE",1],["REAL",1],["REBUILD",0],["RECOVER",0],["RECURSIVE",1],["REDO_BUFFER_SIZE",0],["REDUNDANT",0],["REFERENCE",0],["REFERENCES",1],["REGEXP",1],["REGISTRATION",0],["RELATIONAL",0],["RELAY",0],["RELAYLOG",0],["RELAY_LOG_FILE",0],["RELAY_LOG_POS",0],["RELAY_THREAD",0],["RELEASE",1],["RELOAD",0],["REMOVE",0],["RENAME",1],["REORGANIZE",0],["REPAIR",0],["REPEAT",1],["REPEATABLE",0],["REPLACE",1],["REPLICA",0],["REPLICAS",0],["REPLICATE_DO_DB",0],["REPLICATE_DO_TABLE",0],["REPLICATE_IGNORE_DB",0],["REPLICATE_IGNORE_TABLE",0],["REPLICATE_REWRITE_DB",0],["REPLICATE_WILD_DO_TABLE",0],["REPLICATE_WILD_IGNORE_TABLE",0],["REPLICATION",0],["REQUIRE",1],["REQUIRE_ROW_FORMAT",0],["REQUIRE_TABLE_PRIMARY_KEY_CHECK",0],["RESET",0],["RESIGNAL",1],["RESOURCE",0],["RESPECT",0],["RESTART",0],["RESTORE",0],["RESTRICT",1],["RESUME",0],["RETAIN",0],["RETURN",1],["RETURNED_SQLSTATE",0],["RETURNING",0],["RETURNS",0],["REUSE",0],["REVERSE",0],["REVOKE",1],["RIGHT",1],["RLIKE",1],["ROLE",0],["ROLLBACK",0],["ROLLUP",0],["ROTATE",0],["ROUTINE",0],["ROW",1],["ROWS",1],["ROW_COUNT",0],["ROW_FORMAT",0],["ROW_NUMBER",1],["RTREE",0],["S3",0],["SAVEPOINT",0],["SCHEDULE",0],["SCHEMA",1],["SCHEMAS",1],["SCHEMA_NAME",0],["SECOND",0],["SECONDARY",0],["SECONDARY_ENGINE",0],["SECONDARY_ENGINE_ATTRIBUTE",0],["SECONDARY_LOAD",0],["SECONDARY_UNLOAD",0],["SECOND_MICROSECOND",1],["SECURITY",0],["SELECT",1],["SENSITIVE",1],["SEPARATOR",1],["SERIAL",0],["SERIALIZABLE",0],["SERVER",0],["SESSION",0],["SET",1],["SETS",0],["SHARE",0],["SHOW",1],["SHUTDOWN",0],["SIGNAL",1],["SIGNED",0],["SIMPLE",0],["SKIP",0],["SLAVE",0],["SLOW",0],["SMALLINT",1],["SNAPSHOT",0],["SOCKET",0],["SOME",0],["SONAME",0],["SOUNDS",0],["SOURCE",0],["SOURCE_AUTO_POSITION",0],["SOURCE_BIND",0],["SOURCE_COMPRESSION_ALGORITHMS",0],["SOURCE_CONNECTION_AUTO_FAILOVER",0],["SOURCE_CONNECT_RETRY",0],["SOURCE_DELAY",0],["SOURCE_HEARTBEAT_PERIOD",0],["SOURCE_HOST",0],["SOURCE_LOG_FILE",0],["SOURCE_LOG_POS",0],["SOURCE_PASSWORD",0],["SOURCE_PORT",0],["SOURCE_PUBLIC_KEY_PATH",0],["SOURCE_RETRY_COUNT",0],["SOURCE_SSL",0],["SOURCE_SSL_CA",0],["SOURCE_SSL_CAPATH",0],["SOURCE_SSL_CERT",0],["SOURCE_SSL_CIPHER",0],["SOURCE_SSL_CRL",0],["SOURCE_SSL_CRLPATH",0],["SOURCE_SSL_KEY",0],["SOURCE_SSL_VERIFY_SERVER_CERT",0],["SOURCE_TLS_CIPHERSUITES",0],["SOURCE_TLS_VERSION",0],["SOURCE_USER",0],["SOURCE_ZSTD_COMPRESSION_LEVEL",0],["SPATIAL",1],["SPECIFIC",1],["SQL",1],["SQLEXCEPTION",1],["SQLSTATE",1],["SQLWARNING",1],["SQL_AFTER_GTIDS",0],["SQL_AFTER_MTS_GAPS",0],["SQL_BEFORE_GTIDS",0],["SQL_BIG_RESULT",1],["SQL_BUFFER_RESULT",0],["SQL_CALC_FOUND_ROWS",1],["SQL_NO_CACHE",0],["SQL_SMALL_RESULT",1],["SQL_THREAD",0],["SQL_TSI_DAY",0],["SQL_TSI_HOUR",0],["SQL_TSI_MINUTE",0],["SQL_TSI_MONTH",0],["SQL_TSI_QUARTER",0],["SQL_TSI_SECOND",0],["SQL_TSI_WEEK",0],["SQL_TSI_YEAR",0],["SRID",0],["SSL",1],["STACKED",0],["START",0],["STARTING",1],["STARTS",0],["STATS_AUTO_RECALC",0],["STATS_PERSISTENT",0],["STATS_SAMPLE_PAGES",0],["STATUS",0],["STOP",0],["STORAGE",0],["STORED",1],["STRAIGHT_JOIN",1],["STREAM",0],["STRICT_LOAD",0],["STRING",0],["SUBCLASS_ORIGIN",0],["SUBJECT",0],["SUBPARTITION",0],["SUBPARTITIONS",0],["SUPER",0],["SUSPEND",0],["SWAPS",0],["SWITCHES",0],["SYSTEM",1],["TABLE",1],["TABLES",0],["TABLESAMPLE",1],["TABLESPACE",0],["TABLE_CHECKSUM",0],["TABLE_NAME",0],["TEMPORARY",0],["TEMPTABLE",0],["TERMINATED",1],["TEXT",0],["THAN",0],["THEN",1],["THREAD_PRIORITY",0],["TIES",0],["TIME",0],["TIMESTAMP",0],["TIMESTAMPADD",0],["TIMESTAMPDIFF",0],["TINYBLOB",1],["TINYINT",1],["TINYTEXT",1],["TLS",0],["TO",1],["TRAILING",1],["TRANSACTION",0],["TRIGGER",1],["TRIGGERS",0],["TRUE",1],["TRUNCATE",0],["TYPE",0],["TYPES",0],["UNBOUNDED",0],["UNCOMMITTED",0],["UNDEFINED",0],["UNDO",1],["UNDOFILE",0],["UNDO_BUFFER_SIZE",0],["UNICODE",0],["UNINSTALL",0],["UNION",1],["UNIQUE",1],["UNKNOWN",0],["UNLOCK",1],["UNREGISTER",0],["UNSIGNED",1],["UNTIL",0],["UPDATE",1],["UPGRADE",0],["URI",0],["URL",0],["USAGE",1],["USE",1],["USER",0],["USER_RESOURCES",0],["USE_FRM",0],["USING",1],["UTC_DATE",1],["UTC_TIME",1],["UTC_TIMESTAMP",1],["VALIDATE",0],["VALIDATION",0],["VALUE",0],["VALUES",1],["VARBINARY",1],["VARCHAR",1],["VARCHARACTER",1],["VARIABLES",0],["VARYING",1],["VCPU",0],["VECTOR",0],["VERIFY_KEY_CONSTRAINTS",0],["VIEW",0],["VIRTUAL",1],["VISIBLE",0],["WAIT",0],["WARNINGS",0],["WEEK",0],["WEIGHT_STRING",0],["WHEN",1],["WHERE",1],["WHILE",1],["WINDOW",1],["WITH",1],["WITHOUT",0],["WORK",0],["WRAPPER",0],["WRITE",1],["X509",0],["XA",0],["XID",0],["XML",0],["XOR",1],["YEAR",0],["YEAR_MONTH",1],["ZEROFILL",1],["ZONE",0]]', '$[*]' COLUMNS(word VARCHAR(128) CHARSET utf8mb4 PATH '$[0]',reserved INT PATH '$[1]')) AS j

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.LIBRARIES AS SELECT
  cat.name{fs} AS LIBRARY_CATALOG,
  sch.name{fs} AS LIBRARY_SCHEMA,
  rtn.name AS LIBRARY_NAME,
  IF (CAN_ACCESS_ROUTINE(sch.name, rtn.name, rtn.type, rtn.definer, TRUE),    rtn.definition_utf8, NULL) AS LIBRARY_DEFINITION,
  rtn.external_language AS LANGUAGE,
  rtn.created AS CREATED,
  rtn.last_altered AS LAST_ALTERED,
  rtn.sql_mode AS SQL_MODE,
  rtn.comment AS LIBRARY_COMMENT,
  rtn.definer AS CREATOR
FROM mysql.routines rtn
  JOIN mysql.schemata sch ON rtn.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
WHERE CAN_ACCESS_ROUTINE(sch.name, rtn.name, rtn.type, rtn.definer, FALSE)
  AND rtn.type = 'LIBRARY'

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.PARAMETERS AS SELECT
  cat.name{fs} AS SPECIFIC_CATALOG,
  sch.name{fs} AS SPECIFIC_SCHEMA,
  rtn.name AS SPECIFIC_NAME,
  IF (rtn.type = 'FUNCTION', prm.ordinal_position-1, prm.ordinal_position) AS ORDINAL_POSITION,
  IF (rtn.type = 'FUNCTION' AND prm.ordinal_position = 1, NULL, prm.mode) AS PARAMETER_MODE,
  IF (rtn.type = 'FUNCTION' AND prm.ordinal_position = 1, NULL, prm.name) AS PARAMETER_NAME,
  SUBSTRING_INDEX(SUBSTRING_INDEX(prm.data_type_utf8, '(', 1), ' ', 1) AS DATA_TYPE,
  INTERNAL_DD_CHAR_LENGTH(prm.data_type, prm.char_length, col.name, 0) AS CHARACTER_MAXIMUM_LENGTH,
  INTERNAL_DD_CHAR_LENGTH(prm.data_type, prm.char_length, col.name, 1) AS CHARACTER_OCTET_LENGTH,
  prm.numeric_precision AS NUMERIC_PRECISION,
  IF(ISNULL(prm.numeric_precision), NULL, IFNULL(prm.numeric_scale, 0)) AS NUMERIC_SCALE,
  prm.datetime_precision AS DATETIME_PRECISION,
  CASE prm.data_type  WHEN 'MYSQL_TYPE_STRING' THEN     (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_VAR_STRING' THEN     (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_VARCHAR' THEN     (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_TINY_BLOB' THEN     (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_MEDIUM_BLOB' THEN     (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_BLOB' THEN     (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_VECTOR' THEN     (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_LONG_BLOB' THEN     (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_ENUM' THEN     (IF (cs.name='binary',NULL, cs.name))  WHEN 'MYSQL_TYPE_SET' THEN     (IF (cs.name='binary',NULL, cs.name))  ELSE NULL END AS CHARACTER_SET_NAME,
  CASE prm.data_type  WHEN 'MYSQL_TYPE_STRING' THEN     (IF (cs.name='binary',NULL, col.name))  WHEN 'MYSQL_TYPE_VAR_STRING' THEN     (IF (cs.name='binary',NULL, col.name))  WHEN 'MYSQL_TYPE_VARCHAR' THEN     (IF (cs.name='binary',NULL, col.name))  WHEN 'MYSQL_TYPE_TINY_BLOB' THEN     (IF (cs.name='binary',NULL, col.name))  WHEN 'MYSQL_TYPE_MEDIUM_BLOB' THEN     (IF (cs.name='binary',NULL, col.name))  WHEN 'MYSQL_TYPE_BLOB' THEN     (IF (cs.name='binary',NULL, col.name))  WHEN 'MYSQL_TYPE_VECTOR' THEN     (IF (cs.name='binary',NULL, col.name))  WHEN 'MYSQL_TYPE_LONG_BLOB' THEN     (IF (cs.name='binary',NULL, col.name))  WHEN 'MYSQL_TYPE_ENUM' THEN     (IF (cs.name='binary',NULL, col.name))  WHEN 'MYSQL_TYPE_SET' THEN     (IF (cs.name='binary',NULL, col.name))  ELSE NULL END AS COLLATION_NAME,
  prm.data_type_utf8 AS DTD_IDENTIFIER,
  rtn.type AS ROUTINE_TYPE
FROM mysql.parameters prm JOIN mysql.routines rtn ON prm.routine_id=rtn.id
  JOIN mysql.schemata sch ON rtn.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN mysql.collations col ON prm.collation_id=col.id
  JOIN mysql.character_sets cs ON col.character_set_id=cs.id
WHERE CAN_ACCESS_ROUTINE(sch.name, rtn.name, rtn.type, rtn.definer, FALSE)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.PARTITIONS AS SELECT
  cat.name{fs} AS TABLE_CATALOG,
  sch.name{fs} AS TABLE_SCHEMA,
  tbl.name AS TABLE_NAME,
  part.name AS PARTITION_NAME,
  sub_part.name AS SUBPARTITION_NAME,
  part.number+1 AS PARTITION_ORDINAL_POSITION,
  sub_part.number+1 AS SUBPARTITION_ORDINAL_POSITION,
  CASE WHEN tbl.subpartition_expression IS NULL THEN CASE WHEN locate('secondary_load',part.options) > 0 THEN substring(part.options, locate('secondary_load',part.options)+15, 1) ELSE NULL END ELSE CASE WHEN locate('secondary_load',sub_part.options) > 0 THEN substring(sub_part.options, locate('secondary_load',sub_part.options)+15, 1) ELSE NULL END END AS SECONDARY_LOAD,
  CASE tbl.partition_type  WHEN 'HASH' THEN 'HASH'   WHEN 'RANGE' THEN 'RANGE'   WHEN 'LIST' THEN 'LIST'   WHEN 'AUTO' THEN 'AUTO'   WHEN 'KEY_51' THEN 'KEY'   WHEN 'KEY_55' THEN 'KEY'   WHEN 'LINEAR_KEY_51' THEN 'LINEAR KEY'   WHEN 'LINEAR_KEY_55' THEN 'LINEAR KEY'   WHEN 'LINEAR_HASH' THEN 'LINEAR HASH'   WHEN 'RANGE_COLUMNS' THEN 'RANGE COLUMNS'   WHEN 'LIST_COLUMNS' THEN 'LIST COLUMNS'   ELSE NULL END AS PARTITION_METHOD,
  CASE tbl.subpartition_type  WHEN 'HASH' THEN 'HASH'   WHEN 'RANGE' THEN 'RANGE'   WHEN 'LIST' THEN 'LIST'   WHEN 'AUTO' THEN 'AUTO'   WHEN 'KEY_51' THEN 'KEY'   WHEN 'KEY_55' THEN 'KEY'   WHEN 'LINEAR_KEY_51' THEN 'LINEAR KEY'   WHEN 'LINEAR_KEY_55' THEN 'LINEAR KEY'   WHEN 'LINEAR_HASH' THEN 'LINEAR HASH'   WHEN 'RANGE_COLUMNS' THEN 'RANGE COLUMNS'   WHEN 'LIST_COLUMNS' THEN 'LIST COLUMNS'   ELSE NULL END AS SUBPARTITION_METHOD,
  tbl.partition_expression_utf8 AS PARTITION_EXPRESSION,
  tbl.subpartition_expression_utf8 AS SUBPARTITION_EXPRESSION,
  part.description_utf8 AS PARTITION_DESCRIPTION,
  INTERNAL_TABLE_ROWS(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   IF(sub_part.name IS NULL,      IF(part.name IS NULL, tbl.se_private_data, part_ts.se_private_data),     sub_part_ts.se_private_data), 0, 0,  IFNULL(sub_part.name, part.name)) AS TABLE_ROWS,
  INTERNAL_AVG_ROW_LENGTH(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   IF(sub_part.name IS NULL,      IF(part.name IS NULL, tbl.se_private_data, part_ts.se_private_data),     sub_part_ts.se_private_data), 0, 0,  IFNULL(sub_part.name, part.name)) AS AVG_ROW_LENGTH,
  INTERNAL_DATA_LENGTH(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   IF(sub_part.name IS NULL,      IF(part.name IS NULL, tbl.se_private_data, part_ts.se_private_data),     sub_part_ts.se_private_data), 0, 0,  IFNULL(sub_part.name, part.name)) AS DATA_LENGTH,
  INTERNAL_MAX_DATA_LENGTH(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   IF(sub_part.name IS NULL,      IF(part.name IS NULL, tbl.se_private_data, part_ts.se_private_data),     sub_part_ts.se_private_data), 0, 0,  IFNULL(sub_part.name, part.name)) AS MAX_DATA_LENGTH,
  INTERNAL_INDEX_LENGTH(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   IF(sub_part.name IS NULL,      IF(part.name IS NULL, tbl.se_private_data, part_ts.se_private_data),     sub_part_ts.se_private_data), 0, 0,  IFNULL(sub_part.name, part.name)) AS INDEX_LENGTH,
  INTERNAL_DATA_FREE(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   IF(sub_part.name IS NULL,      IF(part.name IS NULL, tbl.se_private_data, part_ts.se_private_data),     sub_part_ts.se_private_data), 0, 0,  IFNULL(sub_part.name, part.name)) AS DATA_FREE,
  tbl.created AS CREATE_TIME,
  INTERNAL_UPDATE_TIME(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   IF(sub_part.name IS NULL,      IF(part.name IS NULL, tbl.se_private_data, part_ts.se_private_data),     sub_part_ts.se_private_data), 0, 0,  IFNULL(sub_part.name, part.name)) AS UPDATE_TIME,
  INTERNAL_CHECK_TIME(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   IF(sub_part.name IS NULL,      IF(part.name IS NULL, tbl.se_private_data, part_ts.se_private_data),     sub_part_ts.se_private_data), 0, 0,  IFNULL(sub_part.name, part.name)) AS CHECK_TIME,
  INTERNAL_CHECKSUM(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   IF(sub_part.name IS NULL,      IF(part.name IS NULL, tbl.se_private_data, part_ts.se_private_data),     sub_part_ts.se_private_data), 0, 0,  IFNULL(sub_part.name, part.name)) AS CHECKSUM,
  IF(sub_part.name IS NULL,IFNULL(part.comment,''), IFNULL(sub_part.comment,'')) AS PARTITION_COMMENT,
  IF(part.name IS NULL, '', INTERNAL_GET_PARTITION_NODEGROUP( IF(sub_part.name IS NULL, part.options, sub_part.options))) AS NODEGROUP,
  IFNULL(sub_part_ts.name, part_ts.name) AS TABLESPACE_NAME
FROM mysql.tables tbl
  JOIN mysql.schemata sch ON sch.id=tbl.schema_id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  LEFT JOIN mysql.table_partitions part ON part.table_id=tbl.id
  LEFT JOIN mysql.table_partitions sub_part ON sub_part.parent_partition_id=part.id
  LEFT JOIN mysql.tablespaces part_ts ON part_ts.id=part.tablespace_id
  LEFT JOIN mysql.tablespaces sub_part_ts ON sub_part.tablespace_id IS NOT NULL AND sub_part_ts.id=sub_part.tablespace_id
WHERE CAN_ACCESS_TABLE(sch.name, tbl.name)
  AND IS_VISIBLE_DD_OBJECT(tbl.hidden)
  AND part.parent_partition_id IS NULL

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.REFERENTIAL_CONSTRAINTS AS SELECT
  cat.name AS CONSTRAINT_CATALOG,
  sch.name AS CONSTRAINT_SCHEMA,
  fk.name COLLATE utf8mb3_tolower_ci AS CONSTRAINT_NAME,
  fk.referenced_table_catalog AS UNIQUE_CONSTRAINT_CATALOG,
  fk.referenced_table_schema AS UNIQUE_CONSTRAINT_SCHEMA,
  fk.unique_constraint_name AS UNIQUE_CONSTRAINT_NAME,
  fk.match_option AS MATCH_OPTION,
  fk.update_rule AS UPDATE_RULE,
  fk.delete_rule AS DELETE_RULE,
  tbl.name AS TABLE_NAME,
  fk.referenced_table_name AS REFERENCED_TABLE_NAME
FROM mysql.foreign_keys fk
  JOIN mysql.tables tbl ON fk.table_id = tbl.id
  JOIN mysql.schemata sch ON fk.schema_id= sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
WHERE CAN_ACCESS_TABLE(sch.name, tbl.name)
  AND IS_VISIBLE_DD_OBJECT(tbl.hidden)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.RESOURCE_GROUPS AS SELECT
  res.resource_group_name AS RESOURCE_GROUP_NAME,
  res.resource_group_type AS RESOURCE_GROUP_TYPE,
  res.resource_group_enabled AS RESOURCE_GROUP_ENABLED,
  CONVERT_CPU_ID_MASK(res.CPU_ID_MASK) AS VCPU_IDS,
  res.THREAD_PRIORITY AS THREAD_PRIORITY
FROM mysql.resource_groups res
WHERE CAN_ACCESS_RESOURCE_GROUP(res.resource_group_name)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.ROLE_COLUMN_GRANTS AS WITH RECURSIVE role_graph (c_parent_user, c_parent_host,                                 c_from_user, c_from_host,                                 c_to_user, c_to_host, role_path,                                 c_with_admin, c_enabled) AS   ((SELECT       INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),       INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),       CAST('' as CHAR(64) CHARSET utf8mb4),       CAST('' as CHAR(255) CHARSET utf8mb4),       CAST(SHA2(CONCAT(QUOTE(INTERNAL_GET_USERNAME()),'@',                        QUOTE(INTERNAL_GET_HOSTNAME())), 256)            AS CHAR(17000) CHARSET utf8mb4),       CAST('N' as CHAR(1) CHARSET utf8mb4),       FALSE     UNION       SELECT         INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),         ROLE_NAME, ROLE_HOST,         INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),         CAST(SHA2(CONCAT(QUOTE(ROLE_NAME),'@',                   CONVERT(QUOTE(ROLE_HOST) using utf8mb4)), 256)              AS CHAR(17000) CHARSET utf8mb4),         CAST('N' as CHAR(1) CHARSET utf8mb4),         FALSE       FROM JSON_TABLE(INTERNAL_GET_MANDATORY_ROLES_JSON(),            '$[*]' COLUMNS (            ROLE_NAME VARCHAR(255) CHARSET utf8mb4 PATH '$.ROLE_NAME',             ROLE_HOST VARCHAR(255) CHARSET utf8mb4 PATH '$.ROLE_HOST')             ) mandatory_roles       WHERE CONCAT(QUOTE(ROLE_NAME),'@',                    CONVERT(QUOTE(ROLE_HOST) using utf8mb4)) NOT IN             (SELECT CONCAT(QUOTE(FROM_USER),'@',                        CONVERT(QUOTE(FROM_HOST) using utf8mb4))              FROM mysql.role_edges              WHERE TO_USER = INTERNAL_GET_USERNAME() AND              CONVERT(TO_HOST using utf8mb4) = INTERNAL_GET_HOSTNAME())   )   UNION     SELECT c_parent_user, c_parent_host,       FROM_USER, FROM_HOST, TO_USER, TO_HOST,       IF(LOCATE(SHA2(CONCAT(QUOTE(FROM_USER),'@',                      CONVERT(QUOTE(FROM_HOST) using utf8mb4)), 256),                 role_path) = 0,          CONCAT(role_path,'->', SHA2(CONCAT(QUOTE(FROM_USER),'@',           CONVERT(QUOTE(FROM_HOST) using utf8mb4)), 256)), NULL),       WITH_ADMIN_OPTION,       IF(c_enabled OR        INTERNAL_IS_ENABLED_ROLE(FROM_USER, FROM_HOST), TRUE, FALSE)     FROM mysql.role_edges, role_graph     WHERE TO_USER = c_from_user AND           CONVERT(TO_HOST using utf8mb4)= c_from_host AND           role_path IS NOT NULL) SELECT DISTINCT
  INTERNAL_GET_USERNAME(Grantor) AS GRANTOR,
  INTERNAL_GET_HOSTNAME(Grantor) AS GRANTOR_HOST,
  cp.User AS GRANTEE,
  cp.Host AS GRANTEE_HOST,
  'def' AS TABLE_CATALOG,
  cp.Db AS TABLE_SCHEMA,
  cp.Table_name AS TABLE_NAME,
  cp.Column_name AS COLUMN_NAME,
  cp.Column_priv AS PRIVILEGE_TYPE,
  IF(FIND_IN_SET('Grant',tp.Table_priv)>0, 'YES', 'NO') AS IS_GRANTABLE
FROM mysql.tables_priv tp 
   JOIN role_graph rg ON  tp.User = rg.c_from_user AND   CONVERT(tp.Host using utf8mb4) = rg.c_from_host
   JOIN mysql.columns_priv cp ON CONVERT(tp.Host using utf8mb4) = cp.Host AND cp.Db=tp.Db AND cp.User=tp.User AND cp.Table_name=tp.Table_name
WHERE cp.Column_priv > 0
   AND c_to_user != ''
   AND c_enabled = TRUE

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.ROLE_ROUTINE_GRANTS AS WITH RECURSIVE role_graph (c_parent_user, c_parent_host,                                 c_from_user, c_from_host,                                 c_to_user, c_to_host, role_path,                                 c_with_admin, c_enabled) AS   ((SELECT       INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),       INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),       CAST('' as CHAR(64) CHARSET utf8mb4),       CAST('' as CHAR(255) CHARSET utf8mb4),       CAST(SHA2(CONCAT(QUOTE(INTERNAL_GET_USERNAME()),'@',                        QUOTE(INTERNAL_GET_HOSTNAME())), 256)            AS CHAR(17000) CHARSET utf8mb4),       CAST('N' as CHAR(1) CHARSET utf8mb4),       FALSE     UNION       SELECT         INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),         ROLE_NAME, ROLE_HOST,         INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),         CAST(SHA2(CONCAT(QUOTE(ROLE_NAME),'@',                   CONVERT(QUOTE(ROLE_HOST) using utf8mb4)), 256)              AS CHAR(17000) CHARSET utf8mb4),         CAST('N' as CHAR(1) CHARSET utf8mb4),         FALSE       FROM JSON_TABLE(INTERNAL_GET_MANDATORY_ROLES_JSON(),            '$[*]' COLUMNS (            ROLE_NAME VARCHAR(255) CHARSET utf8mb4 PATH '$.ROLE_NAME',             ROLE_HOST VARCHAR(255) CHARSET utf8mb4 PATH '$.ROLE_HOST')             ) mandatory_roles       WHERE CONCAT(QUOTE(ROLE_NAME),'@',                    CONVERT(QUOTE(ROLE_HOST) using utf8mb4)) NOT IN             (SELECT CONCAT(QUOTE(FROM_USER),'@',                        CONVERT(QUOTE(FROM_HOST) using utf8mb4))              FROM mysql.role_edges              WHERE TO_USER = INTERNAL_GET_USERNAME() AND              CONVERT(TO_HOST using utf8mb4) = INTERNAL_GET_HOSTNAME())   )   UNION     SELECT c_parent_user, c_parent_host,       FROM_USER, FROM_HOST, TO_USER, TO_HOST,       IF(LOCATE(SHA2(CONCAT(QUOTE(FROM_USER),'@',                      CONVERT(QUOTE(FROM_HOST) using utf8mb4)), 256),                 role_path) = 0,          CONCAT(role_path,'->', SHA2(CONCAT(QUOTE(FROM_USER),'@',           CONVERT(QUOTE(FROM_HOST) using utf8mb4)), 256)), NULL),       WITH_ADMIN_OPTION,       IF(c_enabled OR        INTERNAL_IS_ENABLED_ROLE(FROM_USER, FROM_HOST), TRUE, FALSE)     FROM mysql.role_edges, role_graph     WHERE TO_USER = c_from_user AND           CONVERT(TO_HOST using utf8mb4)= c_from_host AND           role_path IS NOT NULL) SELECT DISTINCT
  INTERNAL_GET_USERNAME(Grantor) AS GRANTOR,
  INTERNAL_GET_HOSTNAME(Grantor) AS GRANTOR_HOST,
  pp.User AS GRANTEE,
  pp.Host AS GRANTEE_HOST,
  'def' AS SPECIFIC_CATALOG,
  Db AS SPECIFIC_SCHEMA,
  Routine_name AS SPECIFIC_NAME,
  'def' AS ROUTINE_CATALOG,
  Db AS ROUTINE_SCHEMA,
  Routine_name AS ROUTINE_NAME,
  Proc_priv AS PRIVILEGE_TYPE,
  IF(FIND_IN_SET('Grant',Proc_priv)>0, 'YES', 'NO') AS IS_GRANTABLE
FROM mysql.procs_priv pp
   JOIN role_graph rg ON  pp.User = rg.c_from_user AND   CONVERT(pp.Host using utf8mb4) = rg.c_from_host
WHERE pp.Proc_priv > 0
   AND c_to_user != ''
   AND c_enabled = TRUE

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.ROLE_TABLE_GRANTS AS WITH RECURSIVE role_graph (c_parent_user, c_parent_host,                                 c_from_user, c_from_host,                                 c_to_user, c_to_host, role_path,                                 c_with_admin, c_enabled) AS   ((SELECT       INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),       INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),       CAST('' as CHAR(64) CHARSET utf8mb4),       CAST('' as CHAR(255) CHARSET utf8mb4),       CAST(SHA2(CONCAT(QUOTE(INTERNAL_GET_USERNAME()),'@',                        QUOTE(INTERNAL_GET_HOSTNAME())), 256)            AS CHAR(17000) CHARSET utf8mb4),       CAST('N' as CHAR(1) CHARSET utf8mb4),       FALSE     UNION       SELECT         INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),         ROLE_NAME, ROLE_HOST,         INTERNAL_GET_USERNAME(), INTERNAL_GET_HOSTNAME(),         CAST(SHA2(CONCAT(QUOTE(ROLE_NAME),'@',                   CONVERT(QUOTE(ROLE_HOST) using utf8mb4)), 256)              AS CHAR(17000) CHARSET utf8mb4),         CAST('N' as CHAR(1) CHARSET utf8mb4),         FALSE       FROM JSON_TABLE(INTERNAL_GET_MANDATORY_ROLES_JSON(),            '$[*]' COLUMNS (            ROLE_NAME VARCHAR(255) CHARSET utf8mb4 PATH '$.ROLE_NAME',             ROLE_HOST VARCHAR(255) CHARSET utf8mb4 PATH '$.ROLE_HOST')             ) mandatory_roles       WHERE CONCAT(QUOTE(ROLE_NAME),'@',                    CONVERT(QUOTE(ROLE_HOST) using utf8mb4)) NOT IN             (SELECT CONCAT(QUOTE(FROM_USER),'@',                        CONVERT(QUOTE(FROM_HOST) using utf8mb4))              FROM mysql.role_edges              WHERE TO_USER = INTERNAL_GET_USERNAME() AND              CONVERT(TO_HOST using utf8mb4) = INTERNAL_GET_HOSTNAME())   )   UNION     SELECT c_parent_user, c_parent_host,       FROM_USER, FROM_HOST, TO_USER, TO_HOST,       IF(LOCATE(SHA2(CONCAT(QUOTE(FROM_USER),'@',                      CONVERT(QUOTE(FROM_HOST) using utf8mb4)), 256),                 role_path) = 0,          CONCAT(role_path,'->', SHA2(CONCAT(QUOTE(FROM_USER),'@',           CONVERT(QUOTE(FROM_HOST) using utf8mb4)), 256)), NULL),       WITH_ADMIN_OPTION,       IF(c_enabled OR        INTERNAL_IS_ENABLED_ROLE(FROM_USER, FROM_HOST), TRUE, FALSE)     FROM mysql.role_edges, role_graph     WHERE TO_USER = c_from_user AND           CONVERT(TO_HOST using utf8mb4)= c_from_host AND           role_path IS NOT NULL) SELECT DISTINCT
  INTERNAL_GET_USERNAME(Grantor) AS GRANTOR,
  INTERNAL_GET_HOSTNAME(Grantor) AS GRANTOR_HOST,
  tp.User AS GRANTEE,
  tp.Host AS GRANTEE_HOST,
  'def' AS TABLE_CATALOG,
  Db AS TABLE_SCHEMA,
  Table_name AS TABLE_NAME,
  Table_priv AS PRIVILEGE_TYPE,
  IF(FIND_IN_SET('Grant',Table_priv)>0, 'YES', 'NO') AS IS_GRANTABLE
FROM mysql.tables_priv tp
   JOIN role_graph rg ON  tp.User = rg.c_from_user AND   CONVERT(tp.Host using utf8mb4) = rg.c_from_host
WHERE Table_priv > 0
   AND c_to_user != ''
   AND c_enabled = TRUE

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.ROUTINE_LIBRARIES AS SELECT
  cat.name{fs} AS ROUTINE_CATALOG,
  sch.name{fs} AS ROUTINE_SCHEMA,
  rtn.name AS ROUTINE_NAME,
  rtn.type AS ROUTINE_TYPE,
  IF(ISNULL(lib.catalog), cat.name, lib.catalog) AS LIBRARY_CATALOG,
  IF(ISNULL(lib.sch), sch.name, lib.sch) AS LIBRARY_SCHEMA,
  lib.library_name AS LIBRARY_NAME,
  lib.version AS LIBRARY_VERSION
FROM mysql.routines rtn
  JOIN mysql.schemata sch ON rtn.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN JSON_TABLE(GET_DD_PROPERTY_KEY_VALUE(rtn.options,'libraries'), '$[*]' COLUMNS(catalog VARCHAR(64) character set utf8mb4 PATH '$.catalog', sch VARCHAR(100) character set utf8mb4 PATH '$.schema', library_name VARCHAR(100) character set utf8mb4 PATH '$.name', version VARCHAR(100) character set utf8mb4 PATH '$.version' ) ) as lib
WHERE CAN_ACCESS_ROUTINE(sch.name, rtn.name, rtn.type, rtn.definer, FALSE)
  AND rtn.options IS NOT NULL
  AND JSON_VALID(GET_DD_PROPERTY_KEY_VALUE(rtn.options,'libraries')) = 1

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.ROUTINES AS SELECT
  rtn.name AS SPECIFIC_NAME,
  cat.name{fs} AS ROUTINE_CATALOG,
  sch.name{fs} AS ROUTINE_SCHEMA,
  rtn.name AS ROUTINE_NAME,
  rtn.type AS ROUTINE_TYPE,
  IF(rtn.type = 'PROCEDURE', '',    SUBSTRING_INDEX(SUBSTRING_INDEX(     rtn.result_data_type_utf8, '(', 1), ' ', 1)) AS DATA_TYPE,
  INTERNAL_DD_CHAR_LENGTH(rtn.result_data_type,  rtn.result_char_length, coll_result.name, 0) AS CHARACTER_MAXIMUM_LENGTH,
  INTERNAL_DD_CHAR_LENGTH(rtn.result_data_type,  rtn.result_char_length, coll_result.name, 1) AS CHARACTER_OCTET_LENGTH,
  rtn.result_numeric_precision AS NUMERIC_PRECISION,
  rtn.result_numeric_scale AS NUMERIC_SCALE,
  rtn.result_datetime_precision AS DATETIME_PRECISION,
  CASE rtn.result_data_type  WHEN 'MYSQL_TYPE_STRING' THEN     (IF (cs_result.name='binary',NULL, cs_result.name))  WHEN 'MYSQL_TYPE_VAR_STRING' THEN     (IF (cs_result.name='binary',NULL, cs_result.name))  WHEN 'MYSQL_TYPE_VARCHAR' THEN     (IF (cs_result.name='binary',NULL, cs_result.name))  WHEN 'MYSQL_TYPE_TINY_BLOB' THEN     (IF (cs_result.name='binary',NULL, cs_result.name))  WHEN 'MYSQL_TYPE_MEDIUM_BLOB' THEN     (IF (cs_result.name='binary',NULL, cs_result.name))  WHEN 'MYSQL_TYPE_BLOB' THEN     (IF (cs_result.name='binary',NULL, cs_result.name))  WHEN 'MYSQL_TYPE_VECTOR' THEN     (IF (cs_result.name='binary',NULL, cs_result.name))  WHEN 'MYSQL_TYPE_LONG_BLOB' THEN     (IF (cs_result.name='binary',NULL, cs_result.name))  WHEN 'MYSQL_TYPE_ENUM' THEN     (IF (cs_result.name='binary',NULL, cs_result.name))  WHEN 'MYSQL_TYPE_SET' THEN     (IF (cs_result.name='binary',NULL, cs_result.name))  ELSE NULL END AS CHARACTER_SET_NAME,
  CASE rtn.result_data_type  WHEN 'MYSQL_TYPE_STRING' THEN     (IF (cs_result.name='binary',NULL, coll_result.name))  WHEN 'MYSQL_TYPE_VAR_STRING' THEN     (IF (cs_result.name='binary',NULL, coll_result.name))  WHEN 'MYSQL_TYPE_VARCHAR' THEN     (IF (cs_result.name='binary',NULL, coll_result.name))  WHEN 'MYSQL_TYPE_TINY_BLOB' THEN     (IF (cs_result.name='binary',NULL, coll_result.name))  WHEN 'MYSQL_TYPE_MEDIUM_BLOB' THEN     (IF (cs_result.name='binary',NULL, coll_result.name))  WHEN 'MYSQL_TYPE_BLOB' THEN     (IF (cs_result.name='binary',NULL, coll_result.name))  WHEN 'MYSQL_TYPE_VECTOR' THEN     (IF (cs_result.name='binary',NULL, coll_result.name))  WHEN 'MYSQL_TYPE_LONG_BLOB' THEN     (IF (cs_result.name='binary',NULL, coll_result.name))  WHEN 'MYSQL_TYPE_ENUM' THEN     (IF (cs_result.name='binary',NULL, coll_result.name))  WHEN 'MYSQL_TYPE_SET' THEN     (IF (cs_result.name='binary',NULL, coll_result.name))  ELSE NULL END AS COLLATION_NAME,
  IF(rtn.type = 'PROCEDURE', NULL, rtn.result_data_type_utf8) AS DTD_IDENTIFIER,
  IF(rtn.external_language = 'SQL', 'SQL', 'EXTERNAL') AS ROUTINE_BODY,
  IF (CAN_ACCESS_ROUTINE(sch.name, rtn.name, rtn.type, rtn.definer, TRUE),    rtn.definition_utf8, NULL) AS ROUTINE_DEFINITION,
  NULL AS EXTERNAL_NAME,
  rtn.external_language AS EXTERNAL_LANGUAGE,
  'SQL' AS PARAMETER_STYLE,
  IF(rtn.is_deterministic=0, 'NO', 'YES') AS IS_DETERMINISTIC,
  rtn.sql_data_access AS SQL_DATA_ACCESS,
  NULL AS SQL_PATH,
  rtn.security_type AS SECURITY_TYPE,
  rtn.created AS CREATED,
  rtn.last_altered AS LAST_ALTERED,
  rtn.sql_mode AS SQL_MODE,
  rtn.comment AS ROUTINE_COMMENT,
  rtn.definer AS DEFINER,
  cs_client.name AS CHARACTER_SET_CLIENT,
  coll_conn.name AS COLLATION_CONNECTION,
  coll_db.name AS DATABASE_COLLATION
FROM mysql.routines rtn
  JOIN mysql.schemata sch ON rtn.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN mysql.collations coll_client ON coll_client.id=rtn.client_collation_id
  JOIN mysql.character_sets cs_client ON cs_client.id=coll_client.character_set_id
  JOIN mysql.collations coll_conn ON coll_conn.id=rtn.connection_collation_id
  JOIN mysql.collations coll_db ON coll_db.id=rtn.schema_collation_id
  LEFT JOIN mysql.collations coll_result ON coll_result.id=rtn.result_collation_id
  LEFT JOIN mysql.character_sets cs_result ON cs_result.id=coll_result.character_set_id
WHERE CAN_ACCESS_ROUTINE(sch.name, rtn.name, rtn.type, rtn.definer, FALSE)
  AND rtn.type IN ('FUNCTION', 'PROCEDURE')

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.SCHEMATA AS SELECT
  cat.name{fs} AS CATALOG_NAME,
  sch.name{fs} AS SCHEMA_NAME,
  cs.name AS DEFAULT_CHARACTER_SET_NAME,
  col.name AS DEFAULT_COLLATION_NAME,
  NULL AS SQL_PATH,
  sch.default_encryption AS DEFAULT_ENCRYPTION
FROM mysql.schemata sch
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN mysql.collations col ON sch.default_collation_id = col.id
  JOIN mysql.character_sets cs ON col.character_set_id= cs.id
WHERE CAN_ACCESS_DATABASE(sch.name)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.SCHEMATA_EXTENSIONS AS SELECT
  cat.name{fs} AS CATALOG_NAME,
  sch.name{fs} AS SCHEMA_NAME,
  GET_DD_SCHEMA_OPTIONS(sch.options) AS OPTIONS
FROM mysql.schemata sch
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
WHERE CAN_ACCESS_DATABASE(sch.name)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.ST_GEOMETRY_COLUMNS AS SELECT
  cols.TABLE_CATALOG AS TABLE_CATALOG,
  cols.TABLE_SCHEMA AS TABLE_SCHEMA,
  cols.TABLE_NAME AS TABLE_NAME,
  cols.COLUMN_NAME AS COLUMN_NAME,
  srs.SRS_NAME AS SRS_NAME,
  cols.SRS_ID AS SRS_ID,
  cols.DATA_TYPE AS GEOMETRY_TYPE_NAME
FROM INFORMATION_SCHEMA.COLUMNS cols
  LEFT JOIN   INFORMATION_SCHEMA.ST_SPATIAL_REFERENCE_SYSTEMS srs   ON (cols.SRS_ID = srs.SRS_ID)
WHERE DATA_TYPE IN ('geometry','point','linestring','polygon', 'multipoint',              'multilinestring', 'multipolygon','geomcollection')

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.ST_SPATIAL_REFERENCE_SYSTEMS AS SELECT
  name AS SRS_NAME,
  id AS SRS_ID,
  organization AS ORGANIZATION,
  organization_coordsys_id AS ORGANIZATION_COORDSYS_ID,
  definition AS DEFINITION,
  description AS DESCRIPTION
FROM mysql.st_spatial_reference_systems

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.ST_UNITS_OF_MEASURE AS SELECT
  UNIT_NAME AS UNIT_NAME,
  UNIT_TYPE AS UNIT_TYPE,
  CONVERSION_FACTOR AS CONVERSION_FACTOR,
  DESCRIPTION AS DESCRIPTION
FROM JSON_TABLE('[["millimetre","LINEAR","",0.001],["centimetre","LINEAR","",0.01],["metre","LINEAR","",1],["foot","LINEAR","",0.3048],["US survey foot","LINEAR","",0.30480060960121924],["Clarke''s foot","LINEAR","",0.3047972654],["fathom","LINEAR","",1.8288],["nautical mile","LINEAR","",1852],["German legal metre","LINEAR","",1.0000135965],["US survey chain","LINEAR","",20.11684023368047],["US survey link","LINEAR","",0.2011684023368047],["US survey mile","LINEAR","",1609.3472186944375],["kilometre","LINEAR","",1000],["Clarke''s yard","LINEAR","",0.9143917962],["Clarke''s chain","LINEAR","",20.1166195164],["Clarke''s link","LINEAR","",0.201166195164],["British yard (Sears 1922)","LINEAR","",0.9143984146160287],["British foot (Sears 1922)","LINEAR","",0.3047994715386762],["British chain (Sears 1922)","LINEAR","",20.116765121552632],["British link (Sears 1922)","LINEAR","",0.2011676512155263],["British yard (Benoit 1895 A)","LINEAR","",0.9143992],["British foot (Benoit 1895 A)","LINEAR","",0.3047997333333333],["British chain (Benoit 1895 A)","LINEAR","",20.1167824],["British link (Benoit 1895 A)","LINEAR","",0.201167824],["British yard (Benoit 1895 B)","LINEAR","",0.9143992042898124],["British foot (Benoit 1895 B)","LINEAR","",0.30479973476327077],["British chain (Benoit 1895 B)","LINEAR","",20.116782494375872],["British link (Benoit 1895 B)","LINEAR","",0.2011678249437587],["British foot (1865)","LINEAR","",0.30480083333333335],["Indian foot","LINEAR","",0.30479951024814694],["Indian foot (1937)","LINEAR","",0.30479841],["Indian foot (1962)","LINEAR","",0.3047996],["Indian foot (1975)","LINEAR","",0.3047995],["Indian yard","LINEAR","",0.9143985307444408],["Indian yard (1937)","LINEAR","",0.91439523],["Indian yard (1962)","LINEAR","",0.9143988],["Indian yard (1975)","LINEAR","",0.9143985],["Statute mile","LINEAR","",1609.344],["Gold Coast foot","LINEAR","",0.3047997101815088],["British foot (1936)","LINEAR","",0.3048007491],["yard","LINEAR","",0.9144],["chain","LINEAR","",20.1168],["link","LINEAR","",0.201168],["British yard (Sears 1922 truncated)","LINEAR","",0.914398],["British foot (Sears 1922 truncated)","LINEAR","",0.30479933333333337],["British chain (Sears 1922 truncated)","LINEAR","",20.116756],["British link (Sears 1922 truncated)","LINEAR","",0.20116756]]', '$[*]' COLUMNS(UNIT_NAME VARCHAR(255) CHARSET utf8mb4 PATH '$[0]', UNIT_TYPE VARCHAR(7) CHARSET utf8mb4 PATH '$[1]', DESCRIPTION VARCHAR(255) CHARSET utf8mb4 PATH '$[2]', CONVERSION_FACTOR DOUBLE PRECISION PATH '$[3]')) AS ST_UNITS_OF_MEASURE

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.STATISTICS AS SELECT
  cat.name{fs} AS TABLE_CATALOG,
  sch.name{fs} AS TABLE_SCHEMA,
  tbl.name{fs} AS TABLE_NAME,
  IF (idx.type = 'PRIMARY' OR idx.type = 'UNIQUE',0,1) AS NON_UNIQUE,
  sch.name{fs} AS INDEX_SCHEMA,
  idx.name COLLATE utf8mb3_tolower_ci AS INDEX_NAME,
  icu.ordinal_position AS SEQ_IN_INDEX,
  IF (col.hidden = 'SQL', NULL, col.name COLLATE utf8mb3_tolower_ci) AS COLUMN_NAME,
  CASE WHEN icu.order = 'DESC' THEN 'D' WHEN icu.order = 'ASC'  THEN 'A' ELSE NULL END AS COLLATION,
  INTERNAL_INDEX_COLUMN_CARDINALITY(sch.name, tbl.name, idx.name,col.name, idx.ordinal_position,icu.ordinal_position,IF(ISNULL(tbl.partition_type), tbl.engine, ''),tbl.se_private_id,tbl.hidden != 'Visible' OR idx.hidden OR icu.hidden,COALESCE(stat.cardinality, CAST(-1 AS UNSIGNED)),COALESCE(CAST(stat.cached_time as UNSIGNED), 0)) AS CARDINALITY,
  GET_DD_INDEX_SUB_PART_LENGTH(icu.length,col.type, col.char_length, col.collation_id,idx.type) AS SUB_PART,
  NULL AS PACKED,
  IF (col.is_nullable = 1, 'YES','') AS NULLABLE,
  CASE WHEN idx.type = 'SPATIAL' THEN 'SPATIAL' WHEN idx.algorithm = 'SE_PRIVATE' THEN '' ELSE idx.algorithm END  AS INDEX_TYPE,
  IF (idx.type = 'PRIMARY' OR idx.type = 'UNIQUE',     '',IF(INTERNAL_KEYS_DISABLED(tbl.options),'disabled', '')) AS COMMENT,
  idx.comment AS INDEX_COMMENT,
  IF (idx.is_visible, 'YES', 'NO') AS IS_VISIBLE,
  IF (col.hidden = 'SQL', col.generation_expression_utf8, NULL) AS EXPRESSION
FROM mysql.index_column_usage icu
  JOIN mysql.indexes idx ON idx.id=icu.index_id
  JOIN mysql.tables tbl ON idx.table_id=tbl.id
  JOIN mysql.columns col ON icu.column_id=col.id
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN mysql.collations coll ON tbl.collation_id=coll.id
  LEFT JOIN mysql.index_stats stat  ON tbl.name=stat.table_name AND sch.name=stat.schema_name AND idx.name=stat.index_name AND col.name=stat.column_name
WHERE CAN_ACCESS_TABLE(sch.name, tbl.name)
  AND IS_VISIBLE_DD_OBJECT(tbl.hidden, idx.hidden OR icu.hidden, idx.options)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.SHOW_STATISTICS AS SELECT
  cat.name{fs} AS TABLE_CATALOG,
  sch.name{fs} AS TABLE_SCHEMA,
  tbl.name{fs} AS TABLE_NAME,
  IF (idx.type = 'PRIMARY' OR idx.type = 'UNIQUE',0,1) AS NON_UNIQUE,
  sch.name{fs} AS INDEX_SCHEMA,
  idx.name COLLATE utf8mb3_tolower_ci AS INDEX_NAME,
  icu.ordinal_position AS SEQ_IN_INDEX,
  IF (col.hidden = 'SQL', NULL, col.name COLLATE utf8mb3_tolower_ci) AS COLUMN_NAME,
  CASE WHEN icu.order = 'DESC' THEN 'D' WHEN icu.order = 'ASC'  THEN 'A' ELSE NULL END AS COLLATION,
  INTERNAL_INDEX_COLUMN_CARDINALITY(sch.name, tbl.name, idx.name,col.name, idx.ordinal_position,icu.ordinal_position,IF(ISNULL(tbl.partition_type), tbl.engine, ''),tbl.se_private_id,tbl.hidden != 'Visible' OR idx.hidden OR icu.hidden,COALESCE(stat.cardinality, CAST(-1 AS UNSIGNED)),COALESCE(CAST(stat.cached_time as UNSIGNED), 0)) AS CARDINALITY,
  GET_DD_INDEX_SUB_PART_LENGTH(icu.length,col.type, col.char_length, col.collation_id,idx.type) AS SUB_PART,
  NULL AS PACKED,
  IF (col.is_nullable = 1, 'YES','') AS NULLABLE,
  CASE WHEN idx.type = 'SPATIAL' THEN 'SPATIAL' WHEN idx.algorithm = 'SE_PRIVATE' THEN '' ELSE idx.algorithm END  AS INDEX_TYPE,
  IF (idx.type = 'PRIMARY' OR idx.type = 'UNIQUE',     '',IF(INTERNAL_KEYS_DISABLED(tbl.options),'disabled', '')) AS COMMENT,
  idx.comment AS INDEX_COMMENT,
  IF (idx.is_visible, 'YES', 'NO') AS IS_VISIBLE,
  idx.ordinal_position AS INDEX_ORDINAL_POSITION,
  icu.ordinal_position AS COLUMN_ORDINAL_POSITION,
  IF (col.hidden = 'SQL', col.generation_expression_utf8, NULL) AS EXPRESSION
FROM mysql.index_column_usage icu
  JOIN mysql.indexes idx ON idx.id=icu.index_id
  JOIN mysql.tables tbl ON idx.table_id=tbl.id
  JOIN mysql.columns col ON icu.column_id=col.id
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN mysql.collations coll ON tbl.collation_id=coll.id
  LEFT JOIN mysql.index_stats stat  ON tbl.name=stat.table_name AND sch.name=stat.schema_name AND idx.name=stat.index_name AND col.name=stat.column_name
WHERE CAN_ACCESS_TABLE(sch.name, tbl.name)
  AND IS_VISIBLE_DD_OBJECT(tbl.hidden, idx.hidden OR icu.hidden, idx.options)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.TABLE_CONSTRAINTS AS SELECT
  cat.name{fs} AS CONSTRAINT_CATALOG,
  sch.name{fs} AS CONSTRAINT_SCHEMA,
  constraints.CONSTRAINT_NAME AS CONSTRAINT_NAME,
  sch.name{fs} AS TABLE_SCHEMA,
  tbl.name{fs} AS TABLE_NAME,
  constraints.CONSTRAINT_TYPE AS CONSTRAINT_TYPE,
  constraints.ENFORCED AS ENFORCED
FROM mysql.tables tbl
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id = sch.catalog_id
  , LATERAL ( SELECT    idx.name AS CONSTRAINT_NAME,    IF (idx.type='PRIMARY', 'PRIMARY KEY', idx.type) as CONSTRAINT_TYPE,    'YES' as ENFORCED  FROM mysql.indexes idx    WHERE idx.table_id=tbl.id AND idx.type IN ('PRIMARY', 'UNIQUE')          AND IS_VISIBLE_DD_OBJECT(tbl.hidden, idx.hidden, idx.options) UNION ALL  SELECT    fk.name COLLATE utf8mb3_tolower_ci AS CONSTRAINT_NAME,    'FOREIGN KEY' as CONSTRAINT_TYPE,    'YES' as ENFORCED  FROM mysql.foreign_keys fk WHERE fk.table_id=tbl.id UNION ALL  SELECT    cc.name AS CONSTRAINT_NAME,    'CHECK' as CONSTRAINT_TYPE,    cc.enforced as ENFORCED  FROM mysql.check_constraints cc WHERE cc.table_id=tbl.id) constraints
WHERE CAN_ACCESS_TABLE(sch.name, tbl.name)
  AND IS_VISIBLE_DD_OBJECT(tbl.hidden)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.TABLE_CONSTRAINTS_EXTENSIONS AS SELECT
  cat.name{fs} AS CONSTRAINT_CATALOG,
  sch.name{fs} AS CONSTRAINT_SCHEMA,
  tbl.name{fs} AS TABLE_NAME,
  idx.name AS CONSTRAINT_NAME,
  idx.engine_attribute AS ENGINE_ATTRIBUTE,
  idx.secondary_engine_attribute AS SECONDARY_ENGINE_ATTRIBUTE
FROM mysql.indexes idx
  JOIN mysql.tables tbl ON idx.table_id=tbl.id
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
WHERE CAN_ACCESS_TABLE(sch.name, tbl.name)
  AND IS_VISIBLE_DD_OBJECT(tbl.hidden, FALSE, idx.options)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.TABLES AS SELECT
  cat.name{fs} AS TABLE_CATALOG,
  sch.name{fs} AS TABLE_SCHEMA,
  tbl.name{fs} AS TABLE_NAME,
  tbl.type AS TABLE_TYPE,
  IF(tbl.type = 'BASE TABLE', tbl.engine, NULL) AS ENGINE,
  IF(tbl.type = 'VIEW', NULL, 10 /* FRM_VER_TRUE_VARCHAR */) AS VERSION,
  tbl.row_format AS ROW_FORMAT,
  IF (tbl.type = 'VIEW', NULL,INTERNAL_TABLE_ROWS(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   ts.se_private_data,  COALESCE(stat.table_rows, 0),  COALESCE(CAST(stat.cached_time as UNSIGNED), 0))) AS TABLE_ROWS,
  IF (tbl.type = 'VIEW', NULL,INTERNAL_AVG_ROW_LENGTH(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   ts.se_private_data,  COALESCE(stat.avg_row_length, 0),  COALESCE(CAST(stat.cached_time as UNSIGNED), 0))) AS AVG_ROW_LENGTH,
  IF (tbl.type = 'VIEW', NULL,INTERNAL_DATA_LENGTH(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   ts.se_private_data,  COALESCE(stat.data_length, 0),  COALESCE(CAST(stat.cached_time as UNSIGNED), 0))) AS DATA_LENGTH,
  IF (tbl.type = 'VIEW', NULL,INTERNAL_MAX_DATA_LENGTH(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   ts.se_private_data,  COALESCE(stat.max_data_length, 0),  COALESCE(CAST(stat.cached_time as UNSIGNED), 0))) AS MAX_DATA_LENGTH,
  IF (tbl.type = 'VIEW', NULL,INTERNAL_INDEX_LENGTH(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   ts.se_private_data,  COALESCE(stat.index_length, 0),  COALESCE(CAST(stat.cached_time as UNSIGNED), 0))) AS INDEX_LENGTH,
  IF (tbl.type = 'VIEW', NULL,INTERNAL_DATA_FREE(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   ts.se_private_data,  COALESCE(stat.data_free, 0),  COALESCE(CAST(stat.cached_time as UNSIGNED), 0))) AS DATA_FREE,
  IF (tbl.type = 'VIEW', NULL,INTERNAL_AUTO_INCREMENT(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id,   IS_VISIBLE_DD_OBJECT(tbl.hidden, FALSE,    tbl.options) IS FALSE,  ts.se_private_data,  COALESCE(stat.auto_increment, 0),  COALESCE(CAST(stat.cached_time as UNSIGNED), 0), tbl.se_private_data)) AS AUTO_INCREMENT,
  tbl.created AS CREATE_TIME,
  IF (tbl.type = 'VIEW', NULL,INTERNAL_UPDATE_TIME(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   ts.se_private_data,  COALESCE(CAST(stat.update_time as UNSIGNED), 0),  COALESCE(CAST(stat.cached_time as UNSIGNED), 0))) AS UPDATE_TIME,
  IF (tbl.type = 'VIEW', NULL,INTERNAL_CHECK_TIME(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   ts.se_private_data,  COALESCE(CAST(stat.check_time as UNSIGNED), 0),  COALESCE(CAST(stat.cached_time as UNSIGNED), 0))) AS CHECK_TIME,
  col.name AS TABLE_COLLATION,
  IF (tbl.type = 'VIEW', NULL,INTERNAL_CHECKSUM(sch.name, tbl.name,  IF(ISNULL(tbl.partition_type), tbl.engine, ''),  tbl.se_private_id, tbl.hidden != 'Visible',   ts.se_private_data,  COALESCE(stat.checksum, 0),  COALESCE(CAST(stat.cached_time as UNSIGNED), 0))) AS CHECKSUM,
  IF (tbl.type = 'VIEW', NULL,  GET_DD_CREATE_OPTIONS(tbl.options,  IF(IFNULL(tbl.partition_expression, 'NOT_PART_TBL')='NOT_PART_TBL',     0, 1), IF(sch.default_encryption='YES',1,0))) AS CREATE_OPTIONS,
  INTERNAL_GET_COMMENT_OR_ERROR(sch.name, tbl.name, tbl.type, tbl.options, tbl.comment) AS TABLE_COMMENT
FROM mysql.tables tbl
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  LEFT JOIN mysql.collations col ON tbl.collation_id=col.id
  LEFT JOIN mysql.tablespaces ts ON tbl.tablespace_id=ts.id
  LEFT JOIN mysql.table_stats stat ON tbl.name=stat.table_name AND sch.name=stat.schema_name
WHERE CAN_ACCESS_TABLE(sch.name, tbl.name)
  AND IS_VISIBLE_DD_OBJECT(tbl.hidden)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.TABLES_EXTENSIONS AS SELECT
  cat.name{fs} AS TABLE_CATALOG,
  sch.name{fs} AS TABLE_SCHEMA,
  tbl.name{fs} AS TABLE_NAME,
  tbl.engine_attribute AS ENGINE_ATTRIBUTE,
  tbl.secondary_engine_attribute AS SECONDARY_ENGINE_ATTRIBUTE
FROM mysql.tables tbl
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
WHERE CAN_ACCESS_TABLE(sch.name, tbl.name)
  AND IS_VISIBLE_DD_OBJECT(tbl.hidden)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.TABLESPACES_EXTENSIONS AS SELECT
  tsps.name AS TABLESPACE_NAME,
  tsps.engine_attribute AS ENGINE_ATTRIBUTE
FROM mysql.tablespaces tsps

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.TRIGGERS AS SELECT
  cat.name{fs} AS TRIGGER_CATALOG,
  sch.name{fs} AS TRIGGER_SCHEMA,
  trg.name AS TRIGGER_NAME,
  trg.event_type AS EVENT_MANIPULATION,
  cat.name{fs} AS EVENT_OBJECT_CATALOG,
  sch.name{fs} AS EVENT_OBJECT_SCHEMA,
  tbl.name{fs} AS EVENT_OBJECT_TABLE,
  trg.action_order AS ACTION_ORDER,
  NULL AS ACTION_CONDITION,
  trg.action_statement_utf8 AS ACTION_STATEMENT,
  'ROW' AS ACTION_ORIENTATION,
  trg.action_timing AS ACTION_TIMING,
  NULL AS ACTION_REFERENCE_OLD_TABLE,
  NULL AS ACTION_REFERENCE_NEW_TABLE,
  'OLD' AS ACTION_REFERENCE_OLD_ROW,
  'NEW' AS ACTION_REFERENCE_NEW_ROW,
  trg.created AS CREATED,
  trg.sql_mode AS SQL_MODE,
  trg.definer AS DEFINER,
  cs_client.name AS CHARACTER_SET_CLIENT,
  coll_conn.name AS COLLATION_CONNECTION,
  coll_db.name AS DATABASE_COLLATION
FROM mysql.triggers trg JOIN mysql.tables tbl ON tbl.id=trg.table_id
  JOIN mysql.schemata sch ON tbl.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN mysql.collations coll_client ON coll_client.id=trg.client_collation_id
  JOIN mysql.character_sets cs_client ON cs_client.id=coll_client.character_set_id
  JOIN mysql.collations coll_conn ON coll_conn.id=trg.connection_collation_id
  JOIN mysql.collations coll_db ON coll_db.id=trg.schema_collation_id
WHERE tbl.type != 'VIEW'
  AND CAN_ACCESS_TRIGGER(sch.name, tbl.name)
  AND IS_VISIBLE_DD_OBJECT(tbl.hidden)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.USER_ATTRIBUTES AS SELECT
  user AS USER,
  host AS HOST,
  user_attributes->>"$.metadata" AS `ATTRIBUTE`
FROM mysql.user
WHERE CAN_ACCESS_USER(mysql.user.user,mysql.user.host)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.VIEW_ROUTINE_USAGE AS SELECT
  cat.name{fs} AS TABLE_CATALOG,
  sch.name{fs} AS TABLE_SCHEMA,
  vw.name{fs} AS TABLE_NAME,
  vru.routine_catalog{fs} AS SPECIFIC_CATALOG,
  vru.routine_schema{fs} AS SPECIFIC_SCHEMA,
  vru.routine_name AS SPECIFIC_NAME
FROM mysql.tables vw
  JOIN mysql.schemata sch ON vw.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN mysql.view_routine_usage vru ON vru.view_id=vw.id
  JOIN mysql.routines rtn ON vru.routine_catalog= cat.name AND vru.routine_schema= sch.name AND vru.routine_name= rtn.name
WHERE vw.type = 'VIEW'
  AND CAN_ACCESS_ROUTINE(vru.routine_schema, vru.routine_name, rtn.type, rtn.definer, FALSE)
  AND CAN_ACCESS_VIEW(sch.name, vw.name, vw.view_definer, vw.options)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.VIEW_TABLE_USAGE AS SELECT
  cat.name{fs} AS VIEW_CATALOG,
  sch.name{fs} AS VIEW_SCHEMA,
  vw.name{fs} AS VIEW_NAME,
  vtu.table_catalog{fs} AS TABLE_CATALOG,
  vtu.table_schema{fs} AS TABLE_SCHEMA,
  vtu.table_name{fs} AS TABLE_NAME
FROM mysql.tables vw
  JOIN mysql.schemata sch ON vw.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN mysql.view_table_usage vtu ON vtu.view_id=vw.id
WHERE CAN_ACCESS_TABLE(vtu.table_schema, vtu.table_name)
  AND vw.type = 'VIEW'
  AND CAN_ACCESS_VIEW(sch.name, vw.name, vw.view_definer, vw.options)

CREATE OR REPLACE DEFINER=`mysql.infoschema`@`localhost` VIEW information_schema.VIEWS AS SELECT
  cat.name{fs} AS TABLE_CATALOG,
  sch.name{fs} AS TABLE_SCHEMA,
  vw.name{fs} AS TABLE_NAME,
  IF(CAN_ACCESS_VIEW(sch.name, vw.name, vw.view_definer, vw.options)=TRUE,   vw.view_definition_utf8, '') AS VIEW_DEFINITION,
  vw.view_check_option AS CHECK_OPTION,
  vw.view_is_updatable AS IS_UPDATABLE,
  vw.view_definer AS DEFINER,
  IF (vw.view_security_type='DEFAULT', 'DEFINER', vw.view_security_type) AS SECURITY_TYPE,
  cs.name AS CHARACTER_SET_CLIENT,
  conn_coll.name AS COLLATION_CONNECTION
FROM mysql.tables vw
  JOIN mysql.schemata sch ON vw.schema_id=sch.id
  JOIN mysql.catalogs cat ON cat.id=sch.catalog_id
  JOIN mysql.collations conn_coll ON conn_coll.id= vw.view_connection_collation_id
  JOIN mysql.collations client_coll ON client_coll.id= vw.view_client_collation_id
  JOIN mysql.character_sets cs ON cs.id= client_coll.character_set_id
WHERE CAN_ACCESS_TABLE(sch.name, vw.name)
  AND vw.type = 'VIEW'
