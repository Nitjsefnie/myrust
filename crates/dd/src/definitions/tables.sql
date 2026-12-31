CREATE TABLE mysql.catalogs (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  name VARCHAR(64) NOT NULL COLLATE {fs_collation},
  created TIMESTAMP NOT NULL,
  last_altered TIMESTAMP NOT NULL,
  options MEDIUMTEXT,
  PRIMARY KEY (id),
  UNIQUE KEY (name)
) 

INSERT INTO catalogs(id, name, options, created, last_altered) VALUES (1, 'def', NULL, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)

CREATE TABLE mysql.character_sets (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  name VARCHAR(64) NOT NULL COLLATE utf8mb3_general_ci,
  default_collation_id BIGINT UNSIGNED NOT NULL,
  comment VARCHAR(2048) COLLATE utf8mb3_general_ci NOT NULL,
  mb_max_length INT UNSIGNED NOT NULL,
  options MEDIUMTEXT,
  PRIMARY KEY(id),
  UNIQUE KEY(name),
  UNIQUE KEY(default_collation_id),
  FOREIGN KEY (default_collation_id) REFERENCES collations(id)
) 

CREATE TABLE mysql.check_constraints (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  schema_id BIGINT UNSIGNED NOT NULL,
  table_id BIGINT UNSIGNED NOT NULL,
  name VARCHAR(64) NOT NULL COLLATE utf8mb3_tolower_ci,
  enforced ENUM('NO', 'YES') NOT NULL,
  check_clause LONGBLOB NOT NULL,
  check_clause_utf8 LONGTEXT NOT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY (schema_id, name),
  UNIQUE KEY (table_id, name),
  FOREIGN KEY (schema_id) REFERENCES schemata(id),
  FOREIGN KEY (table_id) REFERENCES tables(id)
) 

CREATE TABLE mysql.collations (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  name VARCHAR(64) NOT NULL COLLATE utf8mb3_general_ci,
  character_set_id BIGINT UNSIGNED NOT NULL,
  is_compiled BOOL NOT NULL,
  sort_length INT UNSIGNED NOT NULL,
  pad_attribute ENUM('PAD SPACE', 'NO PAD') NOT NULL,
  options MEDIUMTEXT,
  PRIMARY KEY(id),
  UNIQUE KEY(name),
  KEY(character_set_id),
  FOREIGN KEY (character_set_id) REFERENCES character_sets(id)
) 

CREATE TABLE mysql.column_statistics (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  catalog_id BIGINT UNSIGNED NOT NULL,
  name VARCHAR(255) NOT NULL,
  schema_name VARCHAR(64) NOT NULL COLLATE {fs_collation},
  table_name VARCHAR(64) NOT NULL COLLATE {fs_collation},
  column_name VARCHAR(64) NOT NULL COLLATE                           utf8mb3_tolower_ci,
  histogram JSON NOT NULL,
  options MEDIUMTEXT,
  PRIMARY KEY (id),
  UNIQUE KEY (catalog_id, name),
  UNIQUE KEY (catalog_id, schema_name,                                     table_name, column_name),
  FOREIGN KEY (catalog_id) REFERENCES                                 catalogs (id)
) 

CREATE TABLE mysql.column_type_elements (
  column_id BIGINT UNSIGNED NOT NULL,
  element_index INT UNSIGNED NOT NULL,
  name VARBINARY(1020) NOT NULL,
  PRIMARY KEY(column_id, element_index),
  FOREIGN KEY (column_id) REFERENCES columns(id)
) 

CREATE TABLE mysql.columns (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  table_id BIGINT UNSIGNED NOT NULL,
  name VARCHAR(64) NOT NULL COLLATE utf8mb3_tolower_ci,
  ordinal_position INT UNSIGNED NOT NULL,
  type ENUM(     'MYSQL_TYPE_DECIMAL', 'MYSQL_TYPE_TINY',     'MYSQL_TYPE_SHORT',  'MYSQL_TYPE_LONG',     'MYSQL_TYPE_FLOAT',  'MYSQL_TYPE_DOUBLE',     'MYSQL_TYPE_NULL', 'MYSQL_TYPE_TIMESTAMP',     'MYSQL_TYPE_LONGLONG','MYSQL_TYPE_INT24',     'MYSQL_TYPE_DATE',   'MYSQL_TYPE_TIME',     'MYSQL_TYPE_DATETIME', 'MYSQL_TYPE_YEAR',     'MYSQL_TYPE_NEWDATE', 'MYSQL_TYPE_VARCHAR',     'MYSQL_TYPE_BIT', 'MYSQL_TYPE_TIMESTAMP2',     'MYSQL_TYPE_DATETIME2', 'MYSQL_TYPE_TIME2',     'MYSQL_TYPE_NEWDECIMAL', 'MYSQL_TYPE_ENUM',     'MYSQL_TYPE_SET', 'MYSQL_TYPE_TINY_BLOB',     'MYSQL_TYPE_MEDIUM_BLOB', 'MYSQL_TYPE_LONG_BLOB',     'MYSQL_TYPE_BLOB', 'MYSQL_TYPE_VAR_STRING',     'MYSQL_TYPE_STRING', 'MYSQL_TYPE_GEOMETRY',     'MYSQL_TYPE_JSON', 'MYSQL_TYPE_VECTOR'    ) NOT NULL,
  is_nullable BOOL NOT NULL,
  is_zerofill BOOL,
  is_unsigned BOOL,
  char_length INT UNSIGNED,
  numeric_precision INT UNSIGNED,
  numeric_scale INT UNSIGNED,
  datetime_precision INT UNSIGNED,
  collation_id BIGINT UNSIGNED,
  has_no_default BOOL,
  default_value BLOB,
  default_value_utf8 TEXT,
  default_option BLOB,
  update_option VARCHAR(32),
  is_auto_increment BOOL,
  is_virtual BOOL,
  generation_expression LONGBLOB,
  generation_expression_utf8 LONGTEXT,
  comment VARCHAR(2048) NOT NULL,
  hidden ENUM('Visible', 'SE', 'SQL', 'User') NOT NULL,
  options MEDIUMTEXT,
  se_private_data MEDIUMTEXT,
  column_key ENUM('','PRI','UNI','MUL') NOT NULL,
  column_type_utf8 MEDIUMTEXT NOT NULL,
  srs_id INT UNSIGNED DEFAULT NULL,
  is_explicit_collation BOOL,
  engine_attribute JSON,
  secondary_engine_attribute JSON,
  PRIMARY KEY(id),
  UNIQUE KEY(table_id, name),
  UNIQUE KEY(table_id, ordinal_position),
  KEY(collation_id),
  KEY(srs_id),
  FOREIGN KEY (table_id) REFERENCES tables(id),
  FOREIGN KEY (collation_id) REFERENCES collations(id),
  FOREIGN KEY (srs_id) REFERENCES st_spatial_reference_systems(id)
) 

CREATE TABLE mysql.dd_properties (
  properties MEDIUMBLOB
) 

INSERT INTO dd_properties (properties)VALUES ('DD_VERSION=0')

CREATE TABLE mysql.events (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  schema_id BIGINT UNSIGNED NOT NULL,
  name VARCHAR(64) NOT NULL COLLATE utf8mb3_general_ci,
  definer VARCHAR(288) NOT NULL,
  time_zone VARCHAR(64) NOT NULL,
  definition LONGBLOB NOT NULL,
  definition_utf8 LONGTEXT NOT NULL,
  execute_at DATETIME,
  interval_value INT,
  interval_field ENUM('YEAR','QUARTER','MONTH','DAY','HOUR','MINUTE','WEEK','SECOND','MICROSECOND','YEAR_MONTH','DAY_HOUR','DAY_MINUTE','DAY_SECOND','HOUR_MINUTE','HOUR_SECOND','MINUTE_SECOND','DAY_MICROSECOND','HOUR_MICROSECOND','MINUTE_MICROSECOND','SECOND_MICROSECOND'),
  {sql_mode},
  starts DATETIME,
  ends DATETIME,
  status ENUM('ENABLED', 'DISABLED', 'REPLICA_SIDE_DISABLED') NOT NULL,
  on_completion ENUM('DROP', 'PRESERVE') NOT NULL,
  created TIMESTAMP NOT NULL,
  last_altered TIMESTAMP NOT NULL,
  last_executed DATETIME,
  comment VARCHAR(2048) NOT NULL,
  originator INT UNSIGNED NOT NULL,
  client_collation_id BIGINT UNSIGNED NOT NULL,
  connection_collation_id BIGINT UNSIGNED NOT NULL,
  schema_collation_id BIGINT UNSIGNED NOT NULL,
  options MEDIUMTEXT,
  PRIMARY KEY(id),
  UNIQUE KEY(schema_id, name),
  KEY(client_collation_id),
  KEY(connection_collation_id),
  KEY(schema_collation_id),
  KEY(definer),
  FOREIGN KEY (schema_id) REFERENCES schemata(id),
  FOREIGN KEY (client_collation_id) REFERENCES collations(id),
  FOREIGN KEY (connection_collation_id) REFERENCES collations(id),
  FOREIGN KEY (schema_collation_id) REFERENCES collations(id)
) 

CREATE TABLE mysql.foreign_key_column_usage (
  foreign_key_id BIGINT UNSIGNED NOT NULL,
  ordinal_position INT UNSIGNED NOT NULL,
  column_id BIGINT UNSIGNED NOT NULL,
  referenced_column_name VARCHAR(64) NOT NULL COLLATE utf8mb3_tolower_ci,
  PRIMARY KEY(foreign_key_id, ordinal_position),
  UNIQUE KEY(foreign_key_id, column_id, referenced_column_name),
  KEY(column_id),
  FOREIGN KEY (foreign_key_id) REFERENCES foreign_keys(id),
  FOREIGN KEY (column_id) REFERENCES columns(id)
) 

CREATE TABLE mysql.foreign_keys (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  schema_id BIGINT UNSIGNED NOT NULL,
  table_id BIGINT UNSIGNED NOT NULL,
  name VARCHAR(64) NOT NULL COLLATE utf8mb3_general_ci,
  unique_constraint_name VARCHAR(64) COLLATE utf8mb3_tolower_ci,
  match_option ENUM('NONE', 'PARTIAL', 'FULL') NOT NULL,
  update_rule ENUM(   'NO ACTION', 'RESTRICT',   'CASCADE', 'SET NULL',   'SET DEFAULT' ) NOT NULL,
  delete_rule ENUM(   'NO ACTION', 'RESTRICT',   'CASCADE', 'SET NULL',   'SET DEFAULT' ) NOT NULL,
  referenced_table_catalog VARCHAR(64) NOT NULL COLLATE {fs_collation},
  referenced_table_schema VARCHAR(64) NOT NULL COLLATE {fs_collation},
  referenced_table_name VARCHAR(64) NOT NULL COLLATE {fs_collation},
  options MEDIUMTEXT,
  PRIMARY KEY (id),
  UNIQUE KEY (schema_id, name),
  UNIQUE KEY (table_id, name),
  KEY (referenced_table_catalog, referenced_table_schema, referenced_table_name),
  FOREIGN KEY (schema_id) REFERENCES schemata(id)
) 

CREATE TABLE mysql.index_column_usage (
  index_id BIGINT UNSIGNED NOT NULL,
  ordinal_position INT UNSIGNED NOT NULL,
  column_id BIGINT UNSIGNED NOT NULL,
  length INT UNSIGNED,
  `order` ENUM('UNDEF', 'ASC', 'DESC') NOT NULL,
  hidden BOOL NOT NULL,
  UNIQUE KEY (index_id, ordinal_position),
  UNIQUE KEY (index_id, column_id, hidden),
  KEY (column_id),
  FOREIGN KEY (index_id) REFERENCES indexes(id),
  FOREIGN KEY (column_id) REFERENCES columns(id)
) 

CREATE TABLE mysql.index_partitions (
  partition_id BIGINT UNSIGNED NOT NULL,
  index_id BIGINT UNSIGNED NOT NULL,
  options MEDIUMTEXT,
  se_private_data MEDIUMTEXT,
  tablespace_id BIGINT UNSIGNED,
  PRIMARY KEY(partition_id, index_id),
  KEY(index_id),
  KEY(tablespace_id),
  FOREIGN KEY (partition_id) REFERENCES table_partitions(id),
  FOREIGN KEY (index_id) REFERENCES indexes(id),
  FOREIGN KEY (tablespace_id) REFERENCES tablespaces(id)
) 

CREATE TABLE mysql.index_stats (
  schema_name VARCHAR(64) NOT NULL,
  table_name VARCHAR(64) NOT NULL,
  index_name VARCHAR(64) NOT NULL,
  column_name VARCHAR(64) NOT NULL,
  cardinality BIGINT UNSIGNED,
  cached_time TIMESTAMP NOT NULL,
  UNIQUE KEY (schema_name, table_name, index_name, column_name)
) 

CREATE TABLE mysql.indexes (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  table_id BIGINT UNSIGNED NOT NULL,
  name VARCHAR(64) NOT NULL COLLATE utf8mb3_tolower_ci,
  type ENUM(   'PRIMARY',   'UNIQUE',   'MULTIPLE',   'FULLTEXT',   'SPATIAL' ) NOT NULL,
  algorithm ENUM(   'SE_SPECIFIC',   'BTREE',   'RTREE',   'HASH',   'FULLTEXT' ) NOT NULL,
  is_algorithm_explicit BOOL NOT NULL,
  is_visible BOOL NOT NULL,
  is_generated BOOL NOT NULL,
  hidden BOOL NOT NULL,
  ordinal_position INT UNSIGNED NOT NULL,
  comment VARCHAR(2048) NOT NULL,
  options MEDIUMTEXT,
  se_private_data MEDIUMTEXT,
  tablespace_id BIGINT UNSIGNED,
  engine VARCHAR(64) NOT NULL COLLATE utf8mb3_general_ci,
  engine_attribute JSON,
  secondary_engine_attribute JSON,
  PRIMARY KEY(id),
  UNIQUE KEY(table_id, name),
  KEY(tablespace_id),
  FOREIGN KEY (table_id) REFERENCES tables(id),
  FOREIGN KEY (tablespace_id) REFERENCES tablespaces(id)
) 

CREATE TABLE mysql.parameter_type_elements (
  parameter_id BIGINT UNSIGNED NOT NULL,
  element_index INT UNSIGNED NOT NULL,
  name VARBINARY(1020) NOT NULL,
  PRIMARY KEY(parameter_id, element_index),
  FOREIGN KEY (parameter_id) REFERENCES parameters(id)
) 

CREATE TABLE mysql.parameters (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  routine_id BIGINT UNSIGNED NOT NULL,
  ordinal_position INT UNSIGNED NOT NULL,
  mode ENUM('IN','OUT','INOUT'),
  name VARCHAR(64) COLLATE utf8mb3_general_ci,
  data_type ENUM(     'MYSQL_TYPE_DECIMAL', 'MYSQL_TYPE_TINY',     'MYSQL_TYPE_SHORT',  'MYSQL_TYPE_LONG',     'MYSQL_TYPE_FLOAT',  'MYSQL_TYPE_DOUBLE',     'MYSQL_TYPE_NULL', 'MYSQL_TYPE_TIMESTAMP',     'MYSQL_TYPE_LONGLONG','MYSQL_TYPE_INT24',     'MYSQL_TYPE_DATE',   'MYSQL_TYPE_TIME',     'MYSQL_TYPE_DATETIME', 'MYSQL_TYPE_YEAR',     'MYSQL_TYPE_NEWDATE', 'MYSQL_TYPE_VARCHAR',     'MYSQL_TYPE_BIT', 'MYSQL_TYPE_TIMESTAMP2',     'MYSQL_TYPE_DATETIME2', 'MYSQL_TYPE_TIME2',     'MYSQL_TYPE_NEWDECIMAL', 'MYSQL_TYPE_ENUM',     'MYSQL_TYPE_SET', 'MYSQL_TYPE_TINY_BLOB',     'MYSQL_TYPE_MEDIUM_BLOB',     'MYSQL_TYPE_LONG_BLOB', 'MYSQL_TYPE_BLOB',     'MYSQL_TYPE_VAR_STRING',     'MYSQL_TYPE_STRING', 'MYSQL_TYPE_GEOMETRY',     'MYSQL_TYPE_JSON', 'MYSQL_TYPE_VECTOR'   ) NOT NULL,
  data_type_utf8 MEDIUMTEXT NOT NULL,
  is_zerofill BOOL,
  is_unsigned BOOL,
  char_length INT UNSIGNED,
  numeric_precision INT UNSIGNED,
  numeric_scale INT UNSIGNED,
  datetime_precision INT UNSIGNED,
  collation_id BIGINT UNSIGNED,
  options MEDIUMTEXT,
  PRIMARY KEY(id),
  UNIQUE KEY (routine_id, ordinal_position),
  KEY (collation_id),
  FOREIGN KEY (routine_id) REFERENCES routines(id),
  FOREIGN KEY (collation_id) REFERENCES collations(id)
) 

CREATE TABLE mysql.resource_groups (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  resource_group_name VARCHAR(64) NOT NULL COLLATE utf8mb3_general_ci,
  resource_group_type enum('SYSTEM', 'USER') NOT NULL,
  resource_group_enabled  boolean NOT NULL,
  cpu_id_mask VARCHAR(1024) NOT NULL,
  thread_priority int NOT NULL,
  options MEDIUMTEXT,
  PRIMARY KEY(id),
  UNIQUE KEY (resource_group_name)
) 

CREATE TABLE mysql.routines (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  schema_id BIGINT UNSIGNED NOT NULL,
  name VARCHAR(64) NOT NULL COLLATE utf8mb3_general_ci,
  type ENUM('FUNCTION', 'PROCEDURE', 'LIBRARY') NOT NULL,
  result_data_type ENUM(     'MYSQL_TYPE_DECIMAL', 'MYSQL_TYPE_TINY',     'MYSQL_TYPE_SHORT',  'MYSQL_TYPE_LONG',     'MYSQL_TYPE_FLOAT',  'MYSQL_TYPE_DOUBLE',     'MYSQL_TYPE_NULL', 'MYSQL_TYPE_TIMESTAMP',     'MYSQL_TYPE_LONGLONG','MYSQL_TYPE_INT24',     'MYSQL_TYPE_DATE',   'MYSQL_TYPE_TIME',     'MYSQL_TYPE_DATETIME', 'MYSQL_TYPE_YEAR',     'MYSQL_TYPE_NEWDATE', 'MYSQL_TYPE_VARCHAR',     'MYSQL_TYPE_BIT', 'MYSQL_TYPE_TIMESTAMP2',     'MYSQL_TYPE_DATETIME2', 'MYSQL_TYPE_TIME2',     'MYSQL_TYPE_NEWDECIMAL', 'MYSQL_TYPE_ENUM',     'MYSQL_TYPE_SET', 'MYSQL_TYPE_TINY_BLOB',     'MYSQL_TYPE_MEDIUM_BLOB',     'MYSQL_TYPE_LONG_BLOB', 'MYSQL_TYPE_BLOB',     'MYSQL_TYPE_VAR_STRING',     'MYSQL_TYPE_STRING', 'MYSQL_TYPE_GEOMETRY',     'MYSQL_TYPE_JSON', 'MYSQL_TYPE_VECTOR'   ) DEFAULT NULL,
  result_data_type_utf8 MEDIUMTEXT NOT NULL,
  result_is_zerofill BOOL DEFAULT NULL,
  result_is_unsigned BOOL DEFAULT NULL,
  result_char_length INT UNSIGNED DEFAULT NULL,
  result_numeric_precision INT UNSIGNED DEFAULT NULL,
  result_numeric_scale INT UNSIGNED DEFAULT NULL,
  result_datetime_precision INT UNSIGNED DEFAULT NULL,
  result_collation_id BIGINT UNSIGNED DEFAULT NULL,
  definition LONGBLOB,
  definition_utf8 LONGTEXT,
  parameter_str BLOB,
  is_deterministic BOOL NOT NULL,
  sql_data_access ENUM('CONTAINS SQL', 'NO SQL',      'READS SQL DATA',      'MODIFIES SQL DATA') NOT NULL,
  security_type ENUM('DEFAULT', 'INVOKER', 'DEFINER') NOT NULL,
  definer VARCHAR(288) NOT NULL,
  {sql_mode},
  client_collation_id BIGINT UNSIGNED NOT NULL,
  connection_collation_id BIGINT UNSIGNED NOT NULL,
  schema_collation_id BIGINT UNSIGNED NOT NULL,
  created TIMESTAMP NOT NULL,
  last_altered TIMESTAMP NOT NULL,
  comment TEXT NOT NULL,
  options MEDIUMTEXT,
  external_language VARCHAR(64) NOT NULL DEFAULT 'SQL',
  PRIMARY KEY(id),
  UNIQUE KEY(schema_id, type, name),
  KEY(result_collation_id),
  KEY(client_collation_id),
  KEY(connection_collation_id),
  KEY(schema_collation_id),
  KEY(definer),
  FOREIGN KEY (schema_id) REFERENCES schemata(id),
  FOREIGN KEY (result_collation_id) REFERENCES collations(id),
  FOREIGN KEY (client_collation_id) REFERENCES collations(id),
  FOREIGN KEY (connection_collation_id) REFERENCES collations(id),
  FOREIGN KEY (schema_collation_id) REFERENCES collations(id)
) 

CREATE TABLE mysql.schemata (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  catalog_id BIGINT UNSIGNED NOT NULL,
  name VARCHAR(64) NOT NULL COLLATE {fs_collation},
  default_collation_id BIGINT UNSIGNED NOT NULL,
  created TIMESTAMP NOT NULL,
  last_altered TIMESTAMP NOT NULL,
  options MEDIUMTEXT,
  default_encryption ENUM('NO', 'YES') NOT NULL,
  se_private_data MEDIUMTEXT,
  PRIMARY KEY (id),
  UNIQUE KEY (catalog_id, name),
  KEY (default_collation_id),
  FOREIGN KEY (catalog_id) REFERENCES                                 catalogs(id),
  FOREIGN KEY (default_collation_id)                                 REFERENCES collations(id)
) 

INSERT INTO schemata (catalog_id, name, default_collation_id, created, last_altered, options, default_encryption, se_private_data) VALUES (1,'information_schema',33, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, NULL, 'NO', NULL)

CREATE TABLE mysql.st_spatial_reference_systems (
  id INTEGER UNSIGNED NOT NULL,
  catalog_id BIGINT UNSIGNED NOT NULL,
  name CHARACTER VARYING(80) NOT NULL COLLATE utf8mb3_general_ci,
  last_altered TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
  created TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
  organization CHARACTER VARYING(256) COLLATE utf8mb3_general_ci,
  organization_coordsys_id INTEGER UNSIGNED,
  definition CHARACTER VARYING(4096) NOT NULL,
  description CHARACTER VARYING(2048),
  options MEDIUMTEXT,
  PRIMARY KEY (id),
  UNIQUE KEY SRS_NAME (catalog_id, name),
  UNIQUE KEY ORGANIZATION_AND_ID (catalog_id, organization, organization_coordsys_id),
  FOREIGN KEY (catalog_id) REFERENCES                                   catalogs(id)
) 

INSERT INTO st_spatial_reference_systems (id, catalog_id, name, definition) VALUES (0, 1, '', '')

CREATE TABLE mysql.table_partition_values (
  partition_id BIGINT UNSIGNED NOT NULL,
  list_num SMALLINT UNSIGNED NOT NULL,
  column_num TINYINT UNSIGNED NOT NULL,
  value_utf8 TEXT NULL,
  max_value BOOL NOT NULL,
  PRIMARY KEY(partition_id, list_num, column_num),
  FOREIGN KEY (partition_id) REFERENCES table_partitions(id)
) 

CREATE TABLE mysql.table_partitions (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  table_id BIGINT UNSIGNED NOT NULL,
  parent_partition_id BIGINT UNSIGNED,
  number SMALLINT UNSIGNED NOT NULL,
  name VARCHAR(64) NOT NULL COLLATE utf8mb3_tolower_ci,
  description_utf8 TEXT,
  engine VARCHAR(64) NOT NULL COLLATE utf8mb3_general_ci,
  comment VARCHAR(2048) NOT NULL,
  options MEDIUMTEXT,
  se_private_data MEDIUMTEXT,
  se_private_id BIGINT UNSIGNED,
  tablespace_id BIGINT UNSIGNED,
  PRIMARY KEY(id),
  UNIQUE KEY(table_id, name),
  UNIQUE KEY(table_id, parent_partition_id, number),
  UNIQUE KEY(engine, se_private_id),
  KEY(engine),
  KEY(tablespace_id),
  KEY(parent_partition_id),
  FOREIGN KEY (table_id) REFERENCES tables(id),
  FOREIGN KEY (tablespace_id) REFERENCES tablespaces(id),
  FOREIGN KEY (parent_partition_id) REFERENCES table_partitions(id)
) 

CREATE TABLE mysql.table_stats (
  schema_name VARCHAR(64) NOT NULL,
  table_name VARCHAR(64) NOT NULL,
  table_rows BIGINT UNSIGNED,
  avg_row_length BIGINT UNSIGNED,
  data_length BIGINT UNSIGNED,
  max_data_length BIGINT UNSIGNED,
  index_length BIGINT UNSIGNED,
  data_free BIGINT UNSIGNED,
  auto_increment BIGINT UNSIGNED,
  checksum BIGINT UNSIGNED,
  update_time TIMESTAMP NULL,
  check_time TIMESTAMP NULL,
  cached_time TIMESTAMP NOT NULL,
  PRIMARY KEY (schema_name, table_name)
) 

CREATE TABLE mysql.tables (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  schema_id BIGINT UNSIGNED NOT NULL,
  name VARCHAR(64) NOT NULL COLLATE {fs_collation},
  type ENUM('BASE TABLE', 'VIEW', 'SYSTEM VIEW')NOT NULL,
  engine VARCHAR(64) NOT NULL COLLATE utf8mb3_general_ci,
  mysql_version_id INT UNSIGNED NOT NULL,
  row_format ENUM('Fixed', 'Dynamic', 'Compressed',                'Redundant','Compact','Paged'),
  collation_id BIGINT UNSIGNED,
  comment VARCHAR(2048) NOT NULL,
  hidden ENUM('Visible', 'System', 'SE', 'DDL') NOT NULL,
  options MEDIUMTEXT,
  se_private_data MEDIUMTEXT,
  se_private_id BIGINT UNSIGNED,
  tablespace_id BIGINT UNSIGNED,
  partition_type ENUM(   'HASH','KEY_51','KEY_55',   'LINEAR_HASH','LINEAR_KEY_51',   'LINEAR_KEY_55','RANGE','LIST',   'RANGE_COLUMNS','LIST_COLUMNS',   'AUTO', 'AUTO_LINEAR'),
  partition_expression VARCHAR(2048),
  partition_expression_utf8 VARCHAR(2048),
  default_partitioning ENUM('NO', 'YES', 'NUMBER'),
  subpartition_type ENUM(   'HASH','KEY_51','KEY_55',   'LINEAR_HASH',   'LINEAR_KEY_51',   'LINEAR_KEY_55' ),
  subpartition_expression VARCHAR(2048),
  subpartition_expression_utf8 VARCHAR(2048),
  default_subpartitioning ENUM('NO', 'YES', 'NUMBER'),
  created TIMESTAMP NOT NULL,
  last_altered TIMESTAMP NOT NULL,
  view_definition LONGBLOB,
  view_definition_utf8 LONGTEXT,
  view_check_option ENUM('NONE', 'LOCAL', 'CASCADED'),
  view_is_updatable ENUM('NO', 'YES'),
  view_algorithm ENUM('UNDEFINED', 'TEMPTABLE', 'MERGE'),
  view_security_type ENUM('DEFAULT', 'INVOKER', 'DEFINER'),
  view_definer VARCHAR(288),
  view_client_collation_id BIGINT UNSIGNED,
  view_connection_collation_id BIGINT UNSIGNED,
  view_column_names LONGTEXT,
  last_checked_for_upgrade_version_id INT UNSIGNED NOT NULL,
  engine_attribute JSON,
  secondary_engine_attribute JSON,
  PRIMARY KEY (id),
  UNIQUE KEY (schema_id, name),
  UNIQUE KEY (engine, se_private_id),
  KEY(engine),
  KEY(collation_id),
  KEY(tablespace_id),
  KEY(type),
  KEY(view_client_collation_id),
  KEY(view_connection_collation_id),
  KEY(type, view_definer),
  FOREIGN KEY (schema_id) REFERENCES schemata(id),
  FOREIGN KEY (collation_id) REFERENCES collations(id),
  FOREIGN KEY (tablespace_id) REFERENCES tablespaces(id),
  FOREIGN KEY (view_client_collation_id) REFERENCES collations(id),
  FOREIGN KEY (view_connection_collation_id) REFERENCES collations(id)
) 

CREATE TABLE mysql.tablespace_files (
  tablespace_id BIGINT UNSIGNED NOT NULL,
  ordinal_position INT UNSIGNED NOT NULL,
  file_name VARCHAR(512) NOT NULL,
  se_private_data MEDIUMTEXT,
  UNIQUE KEY (tablespace_id, ordinal_position),
  UNIQUE KEY (file_name),
  FOREIGN KEY (tablespace_id)                                 REFERENCES tablespaces(id)
) 

CREATE TABLE mysql.tablespaces (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  name VARCHAR(268) NOT NULL COLLATE utf8mb3_bin,
  options MEDIUMTEXT,
  se_private_data MEDIUMTEXT,
  comment VARCHAR(2048) NOT NULL,
  engine VARCHAR(64) NOT NULL COLLATE utf8mb3_general_ci,
  engine_attribute JSON,
  PRIMARY KEY(id),
  UNIQUE KEY(name)
) 

CREATE TABLE mysql.triggers (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  schema_id BIGINT UNSIGNED NOT NULL,
  name VARCHAR(64) NOT NULL COLLATE utf8mb3_general_ci,
  event_type ENUM('INSERT', 'UPDATE', 'DELETE') NOT NULL,
  table_id BIGINT UNSIGNED NOT NULL,
  action_timing ENUM('BEFORE', 'AFTER') NOT NULL,
  action_order INT UNSIGNED NOT NULL,
  action_statement LONGBLOB NOT NULL,
  action_statement_utf8 LONGTEXT NOT NULL,
  created TIMESTAMP(2) NOT NULL,
  last_altered TIMESTAMP(2) NOT NULL,
  {sql_mode},
  definer VARCHAR(288) NOT NULL,
  client_collation_id BIGINT UNSIGNED NOT NULL,
  connection_collation_id BIGINT UNSIGNED NOT NULL,
  schema_collation_id BIGINT UNSIGNED NOT NULL,
  options MEDIUMTEXT,
  PRIMARY KEY(id),
  UNIQUE KEY (schema_id, name),
  UNIQUE KEY (table_id, event_type, action_timing, action_order),
  KEY(client_collation_id),
  KEY(connection_collation_id),
  KEY(schema_collation_id),
  KEY(definer),
  FOREIGN KEY (schema_id) REFERENCES schemata(id),
  FOREIGN KEY (table_id) REFERENCES tables(id),
  FOREIGN KEY (client_collation_id) REFERENCES collations(id),
  FOREIGN KEY (connection_collation_id) REFERENCES collations(id),
  FOREIGN KEY (schema_collation_id) REFERENCES collations(id)
) 

CREATE TABLE mysql.view_routine_usage (
  view_id BIGINT UNSIGNED NOT NULL,
  routine_catalog VARCHAR(64) NOT NULL COLLATE {fs_collation},
  routine_schema VARCHAR(64) NOT NULL COLLATE {fs_collation},
  routine_name VARCHAR(64) NOT NULL COLLATE  utf8mb3_general_ci,
  PRIMARY KEY(view_id, routine_catalog, routine_schema, routine_name),
  KEY (routine_catalog, routine_schema, routine_name),
  FOREIGN KEY (view_id) REFERENCES tables(id)
) 

CREATE TABLE mysql.view_table_usage (
  view_id BIGINT UNSIGNED NOT NULL,
  table_catalog VARCHAR(64) NOT NULL COLLATE {fs_collation},
  table_schema VARCHAR(64) NOT NULL COLLATE {fs_collation},
  table_name VARCHAR(64) NOT NULL COLLATE {fs_collation},
  PRIMARY KEY(view_id, table_catalog, table_schema, table_name),
  KEY (table_catalog, table_schema, table_name),
  FOREIGN KEY (view_id) REFERENCES tables(id)
) 
