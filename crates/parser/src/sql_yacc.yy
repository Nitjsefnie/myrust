/*
   Copyright (c) 2000, 2026, Oracle and/or its affiliates.
   Ported from MySQL 9.7.4, sql/sql_yacc.yy: the same tokens, numbers, precedences and rules in the same order.
*/

%{
use crate::PtHintList;
use crate::bison::Tables;
use crate::lex_string::LexString;
use crate::parse_location::Pos;
use crate::sql_parse::Parser;
use strings::CharsetInfo;
type Stop = crate::bison::Stop<crate::error::Reported>;
%}

%start start_entry
%parse-param { p: &mut Parser<'_> }

/* What the scanner gives with a token. */
%type <LexString>
        IDENT IDENT_QUOTED TEXT_STRING DECIMAL_NUM FLOAT_NUM NUM LONG_NUM HEX_NUM LEX_HOSTNAME ULONGLONG_NUM
        DOLLAR_QUOTED_STRING_SYM NCHAR_STRING BIN_NUM
%type <&'static CharsetInfo> UNDERSCORE_CHARSET
%type <Option<Box<PtHintList>>> SELECT_SYM INSERT_SYM REPLACE_SYM UPDATE_SYM DELETE_SYM

%expect 37
%token ABORT_SYM 258
%token ACCESSIBLE_SYM 259
%token ACCOUNT_SYM 260
%token ACTION 261
%token ADD 262
%token ADDDATE_SYM 263
%token AFTER_SYM 264
%token AGAINST 265
%token AGGREGATE_SYM 266
%token ALGORITHM_SYM 267
%token ALL 268
%token ALTER 269
%token ALWAYS_SYM 270
%token OBSOLETE_TOKEN_271 271
%token ANALYZE_SYM 272
%token AND_AND_SYM 273
%token AND_SYM 274
%token ANY_SYM 275
%token AS 276
%token ASC 277
%token ASCII_SYM 278
%token ASENSITIVE_SYM 279
%token AT_SYM 280
%token AUTOEXTEND_SIZE_SYM 281
%token AUTO_INC 282
%token AVG_ROW_LENGTH 283
%token AVG_SYM 284
%token BACKUP_SYM 285
%token BEFORE_SYM 286
%token BEGIN_SYM 287
%token BETWEEN_SYM 288
%token BIGINT_SYM 289
%token BINARY_SYM 290
%token BINLOG_SYM 291
%token BIN_NUM 292
%token BIT_AND_SYM 293
%token BIT_OR_SYM 294
%token BIT_SYM 295
%token BIT_XOR_SYM 296
%token BLOB_SYM 297
%token BLOCK_SYM 298
%token BOOLEAN_SYM 299
%token BOOL_SYM 300
%token BOTH 301
%token BTREE_SYM 302
%token BY 303
%token BYTE_SYM 304
%token CACHE_SYM 305
%token CALL_SYM 306
%token CASCADE 307
%token CASCADED 308
%token CASE_SYM 309
%token CAST_SYM 310
%token CATALOG_NAME_SYM 311
%token CHAIN_SYM 312
%token CHANGE 313
%token CHANGED 314
%token CHANNEL_SYM 315
%token CHARSET 316
%token CHAR_SYM 317
%token CHECKSUM_SYM 318
%token CHECK_SYM 319
%token CIPHER_SYM 320
%token CLASS_ORIGIN_SYM 321
%token CLIENT_SYM 322
%token CLOSE_SYM 323
%token COALESCE 324
%token CODE_SYM 325
%token COLLATE_SYM 326
%token COLLATION_SYM 327
%token COLUMNS 328
%token COLUMN_SYM 329
%token COLUMN_FORMAT_SYM 330
%token COLUMN_NAME_SYM 331
%token COMMENT_SYM 332
%token COMMITTED_SYM 333
%token COMMIT_SYM 334
%token COMPACT_SYM 335
%token COMPLETION_SYM 336
%token COMPRESSED_SYM 337
%token COMPRESSION_SYM 338
%token ENCRYPTION_SYM 339
%token CONCURRENT 340
%token CONDITION_SYM 341
%token CONNECTION_SYM 342
%token CONSISTENT_SYM 343
%token CONSTRAINT 344
%token CONSTRAINT_CATALOG_SYM 345
%token CONSTRAINT_NAME_SYM 346
%token CONSTRAINT_SCHEMA_SYM 347
%token CONTAINS_SYM 348
%token CONTEXT_SYM 349
%token CONTINUE_SYM 350
%token CONVERT_SYM 351
%token COUNT_SYM 352
%token CPU_SYM 353
%token CREATE 354
%token CROSS 355
%token CUBE_SYM 356
%token CURDATE 357
%token CURRENT_SYM 358
%token CURRENT_USER 359
%token CURSOR_SYM 360
%token CURSOR_NAME_SYM 361
%token CURTIME 362
%token DATABASE 363
%token DATABASES 364
%token DATAFILE_SYM 365
%token DATA_SYM 366
%token DATETIME_SYM 367
%token DATE_ADD_INTERVAL 368
%token DATE_SUB_INTERVAL 369
%token DATE_SYM 370
%token DAY_HOUR_SYM 371
%token DAY_MICROSECOND_SYM 372
%token DAY_MINUTE_SYM 373
%token DAY_SECOND_SYM 374
%token DAY_SYM 375
%token DEALLOCATE_SYM 376
%token DECIMAL_NUM 377
%token DECIMAL_SYM 378
%token DECLARE_SYM 379
%token DEFAULT_SYM 380
%token DEFAULT_AUTH_SYM 381
%token DEFINER_SYM 382
%token DELAYED_SYM 383
%token DELAY_KEY_WRITE_SYM 384
%token DELETE_SYM 385
%token DESC 386
%token DESCRIBE 387
%token OBSOLETE_TOKEN_388 388
%token DETERMINISTIC_SYM 389
%token DIAGNOSTICS_SYM 390
%token DIRECTORY_SYM 391
%token DISABLE_SYM 392
%token DISCARD_SYM 393
%token DISK_SYM 394
%token DISTINCT 395
%token DIV_SYM 396
%token DOUBLE_SYM 397
%token DO_SYM 398
%token DROP 399
%token DUAL_SYM 400
%token DUMPFILE 401
%token DUPLICATE_SYM 402
%token DYNAMIC_SYM 403
%token EACH_SYM 404
%token ELSE 405
%token ELSEIF_SYM 406
%token ENABLE_SYM 407
%token ENCLOSED 408
%token END 409
%token ENDS_SYM 410
%token END_OF_INPUT 411
%token ENGINES_SYM 412
%token ENGINE_SYM 413
%token ENUM_SYM 414
%token EQ 415
%token EQUAL_SYM 416
%token ERROR_SYM 417
%token ERRORS 418
%token ESCAPED 419
%token ESCAPE_SYM 420
%token EVENTS_SYM 421
%token EVENT_SYM 422
%token EVERY_SYM 423
%token EXCHANGE_SYM 424
%token EXECUTE_SYM 425
%token EXISTS 426
%token EXIT_SYM 427
%token EXPANSION_SYM 428
%token EXPIRE_SYM 429
%token EXPORT_SYM 430
%token EXTENDED_SYM 431
%token EXTENT_SIZE_SYM 432
%token EXTRACT_SYM 433
%token FALSE_SYM 434
%token FAST_SYM 435
%token FAULTS_SYM 436
%token FETCH_SYM 437
%token FILE_SYM 438
%token FILE_BLOCK_SIZE_SYM 439
%token FILTER_SYM 440
%token FIRST_SYM 441
%token FIXED_SYM 442
%token FLOAT_NUM 443
%token FLOAT_SYM 444
%token FLUSH_SYM 445
%token FOLLOWS_SYM 446
%token FORCE_SYM 447
%token FOREIGN 448
%token FOR_SYM 449
%token FORMAT_SYM 450
%token FOUND_SYM 451
%token FROM 452
%token FULL 453
%token FULLTEXT_SYM 454
%token FUNCTION_SYM 455
%token GE 456
%token GENERAL 457
%token GENERATED 458
%token GROUP_REPLICATION 459
%token GEOMETRYCOLLECTION_SYM 460
%token GEOMETRY_SYM 461
%token GET_FORMAT 462
%token GET_SYM 463
%token GLOBAL_SYM 464
%token GRANT 465
%token GRANTS 466
%token GROUP_SYM 467
%token GROUP_CONCAT_SYM 468
%token GT_SYM 469
%token HANDLER_SYM 470
%token HASH_SYM 471
%token HAVING 472
%token HELP_SYM 473
%token HEX_NUM 474
%token HIGH_PRIORITY 475
%token HOST_SYM 476
%token HOSTS_SYM 477
%token HOUR_MICROSECOND_SYM 478
%token HOUR_MINUTE_SYM 479
%token HOUR_SECOND_SYM 480
%token HOUR_SYM 481
%token IDENT 482
%token IDENTIFIED_SYM 483
%token IDENT_QUOTED 484
%token IF 485
%token IGNORE_SYM 486
%token IGNORE_SERVER_IDS_SYM 487
%token IMPORT 488
%token INDEXES 489
%token INDEX_SYM 490
%token INFILE_SYM 491
%token INITIAL_SIZE_SYM 492
%token INNER_SYM 493
%token INOUT_SYM 494
%token INSENSITIVE_SYM 495
%token INSERT_SYM 496
%token INSERT_METHOD 497
%token INSTANCE_SYM 498
%token INSTALL_SYM 499
%token INTERVAL_SYM 500
%token INTO 501
%token INT_SYM 502
%token INVOKER_SYM 503
%token IN_SYM 504
%token IO_AFTER_GTIDS 505
%token IO_BEFORE_GTIDS 506
%token IO_SYM 507
%token IPC_SYM 508
%token IS 509
%token ISOLATION 510
%token ISSUER_SYM 511
%token ITERATE_SYM 512
%token JOIN_SYM 513
%token JSON_SEPARATOR_SYM 514
%token JSON_SYM 515
%token KEYS 516
%token KEY_BLOCK_SIZE 517
%token KEY_SYM 518
%token KILL_SYM 519
%token LANGUAGE_SYM 520
%token LAST_SYM 521
%token LE 522
%token LEADING 523
%token LEAVES 524
%token LEAVE_SYM 525
%token LEFT 526
%token LESS_SYM 527
%token LEVEL_SYM 528
%token LEX_HOSTNAME 529
%token LIKE 530
%token LIMIT 531
%token LINEAR_SYM 532
%token LINES 533
%token LINESTRING_SYM 534
%token LIST_SYM 535
%token LOAD 536
%token LOCAL_SYM 537
%token OBSOLETE_TOKEN_538 538
%token LOCKS_SYM 539
%token LOCK_SYM 540
%token LOGFILE_SYM 541
%token LOGS_SYM 542
%token LONGBLOB_SYM 543
%token LONGTEXT_SYM 544
%token LONG_NUM 545
%token LONG_SYM 546
%token LOOP_SYM 547
%token LOW_PRIORITY 548
%token LT 549
%token OBSOLETE_TOKEN_550 550
%token OBSOLETE_TOKEN_551 551
%token OBSOLETE_TOKEN_552 552
%token OBSOLETE_TOKEN_553 553
%token OBSOLETE_TOKEN_554 554
%token OBSOLETE_TOKEN_555 555
%token OBSOLETE_TOKEN_556 556
%token OBSOLETE_TOKEN_557 557
%token OBSOLETE_TOKEN_558 558
%token OBSOLETE_TOKEN_559 559
%token OBSOLETE_TOKEN_561 561
%token OBSOLETE_TOKEN_562 562
%token OBSOLETE_TOKEN_563 563
%token OBSOLETE_TOKEN_564 564
%token OBSOLETE_TOKEN_565 565
%token OBSOLETE_TOKEN_566 566
%token OBSOLETE_TOKEN_567 567
%token OBSOLETE_TOKEN_568 568
%token OBSOLETE_TOKEN_569 569
%token OBSOLETE_TOKEN_570 570
%token MASTER_SYM 571
%token OBSOLETE_TOKEN_572 572
%token OBSOLETE_TOKEN_573 573
%token MATCH 574
%token MAX_CONNECTIONS_PER_HOUR 575
%token MAX_QUERIES_PER_HOUR 576
%token MAX_ROWS 577
%token MAX_SIZE_SYM 578
%token MAX_SYM 579
%token MAX_UPDATES_PER_HOUR 580
%token MAX_USER_CONNECTIONS_SYM 581
%token MAX_VALUE_SYM 582
%token MEDIUMBLOB_SYM 583
%token MEDIUMINT_SYM 584
%token MEDIUMTEXT_SYM 585
%token MEDIUM_SYM 586
%token MEMORY_SYM 587
%token MERGE_SYM 588
%token MESSAGE_TEXT_SYM 589
%token MICROSECOND_SYM 590
%token MIGRATE_SYM 591
%token MINUTE_MICROSECOND_SYM 592
%token MINUTE_SECOND_SYM 593
%token MINUTE_SYM 594
%token MIN_ROWS 595
%token MIN_SYM 596
%token MODE_SYM 597
%token MODIFIES_SYM 598
%token MODIFY_SYM 599
%token MOD_SYM 600
%token MONTH_SYM 601
%token MULTILINESTRING_SYM 602
%token MULTIPOINT_SYM 603
%token MULTIPOLYGON_SYM 604
%token MUTEX_SYM 605
%token MYSQL_ERRNO_SYM 606
%token NAMES_SYM 607
%token NAME_SYM 608
%token NATIONAL_SYM 609
%token NATURAL 610
%token NCHAR_STRING 611
%token NCHAR_SYM 612
%token NDBCLUSTER_SYM 613
%token NE 614
%token NEG 615
%token NEVER_SYM 616
%token NEW_SYM 617
%token NEXT_SYM 618
%token NODEGROUP_SYM 619
%token NONE_SYM 620
%token NOT2_SYM 621
%token NOT_SYM 622
%token NOW_SYM 623
%token NO_SYM 624
%token NO_WAIT_SYM 625
%token NO_WRITE_TO_BINLOG 626
%token NULL_SYM 627
%token NUM 628
%token NUMBER_SYM 629
%token NUMERIC_SYM 630
%token NVARCHAR_SYM 631
%token OFFSET_SYM 632
%token ON_SYM 633
%token ONE_SYM 634
%token ONLY_SYM 635
%token OPEN_SYM 636
%token OPTIMIZE 637
%token OPTIMIZER_COSTS_SYM 638
%token OPTIONS_SYM 639
%token OPTION 640
%token OPTIONALLY 641
%token OR2_SYM 642
%token ORDER_SYM 643
%token OR_OR_SYM 644
%token OR_SYM 645
%token OUTER_SYM 646
%token OUTFILE 647
%token OUT_SYM 648
%token OWNER_SYM 649
%token PACK_KEYS_SYM 650
%token PAGE_SYM 651
%token PARAM_MARKER 652
%token PARSER_SYM 653
%token OBSOLETE_TOKEN_654 654
%token PARTIAL 655
%token PARTITION_SYM 656
%token PARTITIONS_SYM 657
%token PARTITIONING_SYM 658
%token PASSWORD 659
%token PHASE_SYM 660
%token PLUGIN_DIR_SYM 661
%token PLUGIN_SYM 662
%token PLUGINS_SYM 663
%token POINT_SYM 664
%token POLYGON_SYM 665
%token PORT_SYM 666
%token POSITION_SYM 667
%token PRECEDES_SYM 668
%token PRECISION 669
%token PREPARE_SYM 670
%token PRESERVE_SYM 671
%token PREV_SYM 672
%token PRIMARY_SYM 673
%token PRIVILEGES 674
%token PROCEDURE_SYM 675
%token PROCESS 676
%token PROCESSLIST_SYM 677
%token PROFILE_SYM 678
%token PROFILES_SYM 679
%token PROXY_SYM 680
%token PURGE 681
%token QUARTER_SYM 682
%token QUERY_SYM 683
%token QUICK 684
%token RANGE_SYM 685
%token READS_SYM 686
%token READ_ONLY_SYM 687
%token READ_SYM 688
%token READ_WRITE_SYM 689
%token REAL_SYM 690
%token REBUILD_SYM 691
%token RECOVER_SYM 692
%token OBSOLETE_TOKEN_693 693
%token REDO_BUFFER_SIZE_SYM 694
%token REDUNDANT_SYM 695
%token REFERENCES 696
%token REGEXP 697
%token RELAY 698
%token RELAYLOG_SYM 699
%token RELAY_LOG_FILE_SYM 700
%token RELAY_LOG_POS_SYM 701
%token RELAY_THREAD 702
%token RELEASE_SYM 703
%token RELOAD 704
%token REMOVE_SYM 705
%token RENAME 706
%token REORGANIZE_SYM 707
%token REPAIR 708
%token REPEATABLE_SYM 709
%token REPEAT_SYM 710
%token REPLACE_SYM 711
%token REPLICATION 712
%token REPLICATE_DO_DB 713
%token REPLICATE_IGNORE_DB 714
%token REPLICATE_DO_TABLE 715
%token REPLICATE_IGNORE_TABLE 716
%token REPLICATE_WILD_DO_TABLE 717
%token REPLICATE_WILD_IGNORE_TABLE 718
%token REPLICATE_REWRITE_DB 719
%token REQUIRE_SYM 720
%token RESET_SYM 721
%token RESIGNAL_SYM 722
%token RESOURCES 723
%token RESTORE_SYM 724
%token RESTRICT 725
%token RESUME_SYM 726
%token RETURNED_SQLSTATE_SYM 727
%token RETURNS_SYM 728
%token RETURN_SYM 729
%token REVERSE_SYM 730
%token REVOKE 731
%token RIGHT 732
%token ROLLBACK_SYM 733
%token ROLLUP_SYM 734
%token ROTATE_SYM 735
%token ROUTINE_SYM 736
%token ROWS_SYM 737
%token ROW_FORMAT_SYM 738
%token ROW_SYM 739
%token ROW_COUNT_SYM 740
%token RTREE_SYM 741
%token SAVEPOINT_SYM 742
%token SCHEDULE_SYM 743
%token SCHEMA_NAME_SYM 744
%token SECOND_MICROSECOND_SYM 745
%token SECOND_SYM 746
%token SECURITY_SYM 747
%token SELECT_SYM 748
%token SENSITIVE_SYM 749
%token SEPARATOR_SYM 750
%token SERIALIZABLE_SYM 751
%token SERIAL_SYM 752
%token SESSION_SYM 753
%token SERVER_SYM 754
%token OBSOLETE_TOKEN_755 755
%token SET_SYM 756
%token SET_VAR 757
%token SHARE_SYM 758
%token SHIFT_LEFT 759
%token SHIFT_RIGHT 760
%token SHOW 761
%token SHUTDOWN 762
%token SIGNAL_SYM 763
%token SIGNED_SYM 764
%token SIMPLE_SYM 765
%token SLAVE 766
%token SLOW 767
%token SMALLINT_SYM 768
%token SNAPSHOT_SYM 769
%token SOCKET_SYM 770
%token SONAME_SYM 771
%token SOUNDS_SYM 772
%token SOURCE_SYM 773
%token SPATIAL_SYM 774
%token SPECIFIC_SYM 775
%token SQLEXCEPTION_SYM 776
%token SQLSTATE_SYM 777
%token SQLWARNING_SYM 778
%token SQL_AFTER_GTIDS 779
%token SQL_AFTER_MTS_GAPS 780
%token SQL_BEFORE_GTIDS 781
%token SQL_BIG_RESULT 782
%token SQL_BUFFER_RESULT 783
%token OBSOLETE_TOKEN_784 784
%token SQL_CALC_FOUND_ROWS 785
%token SQL_NO_CACHE_SYM 786
%token SQL_SMALL_RESULT 787
%token SQL_SYM 788
%token SQL_THREAD 789
%token SSL_SYM 790
%token STACKED_SYM 791
%token STARTING 792
%token STARTS_SYM 793
%token START_SYM 794
%token STATS_AUTO_RECALC_SYM 795
%token STATS_PERSISTENT_SYM 796
%token STATS_SAMPLE_PAGES_SYM 797
%token STATUS_SYM 798
%token STDDEV_SAMP_SYM 799
%token STD_SYM 800
%token STOP_SYM 801
%token STORAGE_SYM 802
%token STORED_SYM 803
%token STRAIGHT_JOIN 804
%token STRING_SYM 805
%token SUBCLASS_ORIGIN_SYM 806
%token SUBDATE_SYM 807
%token SUBJECT_SYM 808
%token SUBPARTITIONS_SYM 809
%token SUBPARTITION_SYM 810
%token SUBSTRING 811
%token SUM_SYM 812
%token SUPER_SYM 813
%token SUSPEND_SYM 814
%token SWAPS_SYM 815
%token SWITCHES_SYM 816
%token SYSDATE 817
%token TABLES 818
%token TABLESPACE_SYM 819
%token OBSOLETE_TOKEN_820 820
%token TABLE_SYM 821
%token TABLE_CHECKSUM_SYM 822
%token TABLE_NAME_SYM 823
%token TEMPORARY 824
%token TEMPTABLE_SYM 825
%token TERMINATED 826
%token TEXT_STRING 827
%token TEXT_SYM 828
%token THAN_SYM 829
%token THEN_SYM 830
%token TIMESTAMP_SYM 831
%token TIMESTAMP_ADD 832
%token TIMESTAMP_DIFF 833
%token TIME_SYM 834
%token TINYBLOB_SYM 835
%token TINYINT_SYM 836
%token TINYTEXT_SYN 837
%token TO_SYM 838
%token TRAILING 839
%token TRANSACTION_SYM 840
%token TRIGGERS_SYM 841
%token TRIGGER_SYM 842
%token TRIM 843
%token TRUE_SYM 844
%token TRUNCATE_SYM 845
%token TYPES_SYM 846
%token TYPE_SYM 847
%token OBSOLETE_TOKEN_848 848
%token ULONGLONG_NUM 849
%token UNCOMMITTED_SYM 850
%token UNDEFINED_SYM 851
%token UNDERSCORE_CHARSET 852
%token UNDOFILE_SYM 853
%token UNDO_BUFFER_SIZE_SYM 854
%token UNDO_SYM 855
%token UNICODE_SYM 856
%token UNINSTALL_SYM 857
%token UNION_SYM 858
%token UNIQUE_SYM 859
%token UNKNOWN_SYM 860
%token UNLOCK_SYM 861
%token UNSIGNED_SYM 862
%token UNTIL_SYM 863
%token UPDATE_SYM 864
%token UPGRADE_SYM 865
%token USAGE 866
%token USER 867
%token USE_FRM 868
%token USE_SYM 869
%token USING 870
%token UTC_DATE_SYM 871
%token UTC_TIMESTAMP_SYM 872
%token UTC_TIME_SYM 873
%token VALIDATION_SYM 874
%token VALUES 875
%token VALUE_SYM 876
%token VARBINARY_SYM 877
%token VARCHAR_SYM 878
%token VARIABLES 879
%token VARIANCE_SYM 880
%token VARYING 881
%token VAR_SAMP_SYM 882
%token VIEW_SYM 883
%token VIRTUAL_SYM 884
%token WAIT_SYM 885
%token WARNINGS 886
%token WEEK_SYM 887
%token WEIGHT_STRING_SYM 888
%token WHEN_SYM 889
%token WHERE 890
%token WHILE_SYM 891
%token WITH 892
%token OBSOLETE_TOKEN_893 893
%token WITH_ROLLUP_SYM 894
%token WITHOUT_SYM 895
%token WORK_SYM 896
%token WRAPPER_SYM 897
%token WRITE_SYM 898
%token X509_SYM 899
%token XA_SYM 900
%token XID_SYM 901
%token XML_SYM 902
%token XOR 903
%token YEAR_MONTH_SYM 904
%token YEAR_SYM 905
%token ZEROFILL_SYM 906
%token JSON_UNQUOTED_SEPARATOR_SYM 907
%token PERSIST_SYM 908
%token ROLE_SYM 909
%token ADMIN_SYM 910
%token INVISIBLE_SYM 911
%token VISIBLE_SYM 912
%token EXCEPT_SYM 913
%token COMPONENT_SYM 914
%token RECURSIVE_SYM 915
%token GRAMMAR_SELECTOR_EXPR 916
%token GRAMMAR_SELECTOR_GCOL 917
%token GRAMMAR_SELECTOR_PART 918
%token GRAMMAR_SELECTOR_CTE 919
%token JSON_OBJECTAGG 920
%token JSON_ARRAYAGG 921
%token OF_SYM 922
%token SKIP_SYM 923
%token LOCKED_SYM 924
%token NOWAIT_SYM 925
%token GROUPING_SYM 926
%token PERSIST_ONLY_SYM 927
%token HISTOGRAM_SYM 928
%token BUCKETS_SYM 929
%token OBSOLETE_TOKEN_930 930
%token CLONE_SYM 931
%token CUME_DIST_SYM 932
%token DENSE_RANK_SYM 933
%token EXCLUDE_SYM 934
%token FIRST_VALUE_SYM 935
%token FOLLOWING_SYM 936
%token GROUPS_SYM 937
%token LAG_SYM 938
%token LAST_VALUE_SYM 939
%token LEAD_SYM 940
%token NTH_VALUE_SYM 941
%token NTILE_SYM 942
%token NULLS_SYM 943
%token OTHERS_SYM 944
%token OVER_SYM 945
%token PERCENT_RANK_SYM 946
%token PRECEDING_SYM 947
%token RANK_SYM 948
%token RESPECT_SYM 949
%token ROW_NUMBER_SYM 950
%token TIES_SYM 951
%token UNBOUNDED_SYM 952
%token WINDOW_SYM 953
%token EMPTY_SYM 954
%token JSON_TABLE_SYM 955
%token NESTED_SYM 956
%token ORDINALITY_SYM 957
%token PATH_SYM 958
%token HISTORY_SYM 959
%token REUSE_SYM 960
%token SRID_SYM 961
%token THREAD_PRIORITY_SYM 962
%token RESOURCE_SYM 963
%token SYSTEM_SYM 964
%token VCPU_SYM 965
%token OBSOLETE_TOKEN_966 966
%token OBSOLETE_TOKEN_967 967
%token RESTART_SYM 968
%token DEFINITION_SYM 969
%token DESCRIPTION_SYM 970
%token ORGANIZATION_SYM 971
%token REFERENCE_SYM 972
%token ACTIVE_SYM 973
%token INACTIVE_SYM 974
%token LATERAL_SYM 975
%token ARRAY_SYM 976
%token MEMBER_SYM 977
%token OPTIONAL_SYM 978
%token SECONDARY_SYM 979
%token SECONDARY_ENGINE_SYM 980
%token SECONDARY_LOAD_SYM 981
%token SECONDARY_UNLOAD_SYM 982
%token RETAIN_SYM 983
%token OLD_SYM 984
%token ENFORCED_SYM 985
%token OJ_SYM 986
%token NETWORK_NAMESPACE_SYM 987
%token RANDOM_SYM 988
%token OBSOLETE_TOKEN_989 989
%token OBSOLETE_TOKEN_990 990
%token PRIVILEGE_CHECKS_USER_SYM 991
%token OBSOLETE_TOKEN_992 992
%token REQUIRE_ROW_FORMAT_SYM 993
%token PASSWORD_LOCK_TIME_SYM 994
%token FAILED_LOGIN_ATTEMPTS_SYM 995
%token REQUIRE_TABLE_PRIMARY_KEY_CHECK_SYM 996
%token STREAM_SYM 997
%token OFF_SYM 998
%token RETURNING_SYM 999
%token YYUNDEF 1150
%token JSON_VALUE_SYM 1151
%token TLS_SYM 1152
%token ATTRIBUTE_SYM 1153
%token ENGINE_ATTRIBUTE_SYM 1154
%token SECONDARY_ENGINE_ATTRIBUTE_SYM 1155
%token SOURCE_CONNECTION_AUTO_FAILOVER_SYM 1156
%token ZONE_SYM 1157
%token GRAMMAR_SELECTOR_DERIVED_EXPR 1158
%token REPLICA_SYM 1159
%token REPLICAS_SYM 1160
%token ASSIGN_GTIDS_TO_ANONYMOUS_TRANSACTIONS_SYM 1161
%token GET_SOURCE_PUBLIC_KEY_SYM 1162
%token SOURCE_AUTO_POSITION_SYM 1163
%token SOURCE_BIND_SYM 1164
%token SOURCE_COMPRESSION_ALGORITHM_SYM 1165
%token SOURCE_CONNECT_RETRY_SYM 1166
%token SOURCE_DELAY_SYM 1167
%token SOURCE_HEARTBEAT_PERIOD_SYM 1168
%token SOURCE_HOST_SYM 1169
%token SOURCE_LOG_FILE_SYM 1170
%token SOURCE_LOG_POS_SYM 1171
%token SOURCE_PASSWORD_SYM 1172
%token SOURCE_PORT_SYM 1173
%token SOURCE_PUBLIC_KEY_PATH_SYM 1174
%token SOURCE_RETRY_COUNT_SYM 1175
%token SOURCE_SSL_SYM 1176
%token SOURCE_SSL_CA_SYM 1177
%token SOURCE_SSL_CAPATH_SYM 1178
%token SOURCE_SSL_CERT_SYM 1179
%token SOURCE_SSL_CIPHER_SYM 1180
%token SOURCE_SSL_CRL_SYM 1181
%token SOURCE_SSL_CRLPATH_SYM 1182
%token SOURCE_SSL_KEY_SYM 1183
%token SOURCE_SSL_VERIFY_SERVER_CERT_SYM 1184
%token SOURCE_TLS_CIPHERSUITES_SYM 1185
%token SOURCE_TLS_VERSION_SYM 1186
%token SOURCE_USER_SYM 1187
%token SOURCE_ZSTD_COMPRESSION_LEVEL_SYM 1188
%token ST_COLLECT_SYM 1189
%token KEYRING_SYM 1190
%token AUTHENTICATION_SYM 1191
%token FACTOR_SYM 1192
%token FINISH_SYM 1193
%token INITIATE_SYM 1194
%token REGISTRATION_SYM 1195
%token UNREGISTER_SYM 1196
%token INITIAL_SYM 1197
%token CHALLENGE_RESPONSE_SYM 1198
%token GTID_ONLY_SYM 1199
%token INTERSECT_SYM 1200
%token BULK_SYM 1201
%token URL_SYM 1202
%token GENERATE_SYM 1203
%token DOLLAR_QUOTED_STRING_SYM 1204
%token PARSE_TREE_SYM 1205
%token LOG_SYM 1206
%token GTIDS_SYM 1207
%token PARALLEL_SYM 1208
%token S3_SYM 1209
%token QUALIFY_SYM 1210
%token AUTO_SYM 1211
%token MANUAL_SYM 1212
%token BERNOULLI_SYM 1213
%token TABLESAMPLE_SYM 1214
%token VECTOR_SYM 1215
%token PARAMETERS_SYM 1216
%token HEADER_SYM 1217
%token LIBRARY_SYM 1218
%token URI_SYM 1219
%token DUALITY_SYM 1220
%token RELATIONAL_SYM 1221
%token JSON_DUALITY_OBJECT_SYM 1222
%token ABSENT_SYM 1223
%token FILE_FORMAT_SYM 1224
%token FILES_SYM 1225
%token FILE_NAME_SYM 1226
%token FILE_PATTERN_SYM 1227
%token FILE_PREFIX_SYM 1228
%token ALLOW_MISSING_FILES_SYM 1229
%token AUTO_REFRESH_SYM 1230
%token AUTO_REFRESH_SOURCE_SYM 1231
%token VERIFY_KEY_CONSTRAINTS_SYM 1232
%token STRICT_LOAD_SYM 1233
%token EXTERNAL_FORMAT_SYM 1234
%token EXTERNAL_SYM 1235
%token MATERIALIZED_SYM 1236
%token GUIDED_SYM 1237
%token SETS_SYM 1238
%token VALIDATE_SYM 1239
%token MASKING_SYM 1240
%token POLICY_SYM 1241
%token GRAMMAR_SELECTOR_MASKING_EXPR 1242
%left KEYWORD_USED_AS_IDENT
%nonassoc TEXT_STRING
%left KEYWORD_USED_AS_KEYWORD
%right UNIQUE_SYM KEY_SYM
%left UNION_SYM EXCEPT_SYM
%left INTERSECT_SYM
%left CONDITIONLESS_JOIN
%left JOIN_SYM INNER_SYM CROSS STRAIGHT_JOIN NATURAL LEFT RIGHT ON_SYM USING
%left SET_VAR
%left OR_SYM OR2_SYM
%left XOR
%left AND_SYM AND_AND_SYM
%left BETWEEN_SYM CASE_SYM WHEN_SYM THEN_SYM ELSE
%left EQ EQUAL_SYM GE GT_SYM LE LT NE IS LIKE REGEXP IN_SYM
%left '|'
%left '&'
%left SHIFT_LEFT SHIFT_RIGHT
%left '-' '+'
%left '*' '/' '%' DIV_SYM MOD_SYM
%left '^'
%left OR_OR_SYM
%left NEG '~'
%right NOT_SYM NOT2_SYM
%right BINARY_SYM COLLATE_SYM
%left INTERVAL_SYM
%left PREFER_PARENTHESES
%left '(' ')'
%left EMPTY_FROM_CLAUSE
%right INTO

%%

start_entry:
          sql_statement
        | GRAMMAR_SELECTOR_EXPR bit_expr END_OF_INPUT
        | GRAMMAR_SELECTOR_PART partition_clause END_OF_INPUT
        | GRAMMAR_SELECTOR_GCOL IDENT_sys '(' expr ')' END_OF_INPUT
        | GRAMMAR_SELECTOR_CTE table_subquery END_OF_INPUT
        | GRAMMAR_SELECTOR_DERIVED_EXPR expr END_OF_INPUT
        | GRAMMAR_SELECTOR_MASKING_EXPR expr END_OF_INPUT
        ;

sql_statement:
          END_OF_INPUT
        | simple_statement_or_begin { p.lip.end_of_statement(); } ';' opt_end_of_input
        | simple_statement_or_begin END_OF_INPUT
        ;

opt_end_of_input:
          %empty
        | END_OF_INPUT
        ;

simple_statement_or_begin:
          simple_statement
        | begin_stmt
        ;

simple_statement:
          alter_database_stmt
        | alter_event_stmt
        | alter_function_stmt
        | alter_instance_stmt
        | alter_library_stmt
        | alter_logfile_stmt
        | alter_procedure_stmt
        | alter_resource_group_stmt
        | alter_server_stmt
        | alter_tablespace_stmt
        | alter_undo_tablespace_stmt
        | alter_table_stmt
        | alter_user_stmt
        | alter_view_stmt
        | analyze_table_stmt
        | binlog_base64_event
        | call_stmt
        | change_replication_stmt
        | check_table_stmt
        | checksum
        | clone_stmt
        | commit
        | create
        | create_index_stmt
        | create_library_stmt
        | create_masking_policy_stmt
        | create_resource_group_stmt
        | create_role_stmt
        | create_srs_stmt
        | create_table_stmt
        | deallocate
        | delete_stmt
        | describe_stmt
        | do_stmt
        | drop_database_stmt
        | drop_event_stmt
        | drop_function_stmt
        | drop_index_stmt
        | drop_library_stmt
        | drop_logfile_stmt
        | drop_masking_policy_stmt
        | drop_procedure_stmt
        | drop_resource_group_stmt
        | drop_role_stmt
        | drop_server_stmt
        | drop_srs_stmt
        | drop_tablespace_stmt
        | drop_undo_tablespace_stmt
        | drop_table_stmt
        | drop_trigger_stmt
        | drop_user_stmt
        | drop_view_stmt
        | execute
        | explain_stmt
        | flush
        | get_diagnostics
        | group_replication
        | grant
        | handler_stmt
        | help
        | import_stmt
        | insert_stmt
        | install_stmt
        | kill
        | load_stmt
        | lock
        | optimize_table_stmt
        | keycache_stmt
        | preload_stmt
        | prepare
        | purge
        | release
        | rename
        | repair_table_stmt
        | replace_stmt
        | reset
        | resignal_stmt
        | restart_server_stmt
        | revoke
        | rollback
        | savepoint
        | select_stmt
        | set
        | set_resource_group_stmt
        | set_role_stmt
        | show_binary_log_status_stmt
        | show_binary_logs_stmt
        | show_binlog_events_stmt
        | show_character_set_stmt
        | show_collation_stmt
        | show_columns_stmt
        | show_count_errors_stmt
        | show_count_warnings_stmt
        | show_create_database_stmt
        | show_create_event_stmt
        | show_create_function_stmt
        | show_create_library_stmt
        | show_create_masking_policy_stmt
        | show_create_procedure_stmt
        | show_create_table_stmt
        | show_create_trigger_stmt
        | show_create_user_stmt
        | show_create_view_stmt
        | show_databases_stmt
        | show_engine_logs_stmt
        | show_engine_mutex_stmt
        | show_engine_status_stmt
        | show_engines_stmt
        | show_errors_stmt
        | show_events_stmt
        | show_function_code_stmt
        | show_function_status_stmt
        | show_grants_stmt
        | show_keys_stmt
        | show_library_status_stmt
        | show_open_tables_stmt
        | show_parse_tree_stmt
        | show_plugins_stmt
        | show_privileges_stmt
        | show_procedure_code_stmt
        | show_procedure_status_stmt
        | show_processlist_stmt
        | show_profile_stmt
        | show_profiles_stmt
        | show_relaylog_events_stmt
        | show_replica_status_stmt
        | show_replicas_stmt
        | show_status_stmt
        | show_table_status_stmt
        | show_tables_stmt
        | show_triggers_stmt
        | show_variables_stmt
        | show_warnings_stmt
        | shutdown_stmt
        | signal_stmt
        | start
        | start_replica_stmt
        | stop_replica_stmt
        | truncate_stmt
        | uninstall
        | unlock
        | update_stmt
        | use
        | xa
        ;

deallocate:
          deallocate_or_drop PREPARE_SYM ident
        ;

deallocate_or_drop:
          DEALLOCATE_SYM
        | DROP
        ;

prepare:
          PREPARE_SYM ident FROM prepare_src
        ;

prepare_src:
          TEXT_STRING_sys
        | '@' ident_or_text
        ;

execute:
          EXECUTE_SYM ident {} execute_using
        ;

execute_using:
          %empty
        | USING execute_var_list
        ;

execute_var_list:
          execute_var_list ',' execute_var_ident
        | execute_var_ident
        ;

execute_var_ident:
          '@' ident_or_text
        ;

help:
          HELP_SYM {} ident_or_text
        ;

change_replication_stmt:
          CHANGE REPLICATION SOURCE_SYM TO_SYM {} source_defs opt_channel
        | CHANGE REPLICATION FILTER_SYM {} filter_defs opt_channel
        ;

filter_defs:
          filter_def
        | filter_defs ',' filter_def
        ;

filter_def:
          REPLICATE_DO_DB EQ opt_filter_db_list
        | REPLICATE_IGNORE_DB EQ opt_filter_db_list
        | REPLICATE_DO_TABLE EQ opt_filter_table_list
        | REPLICATE_IGNORE_TABLE EQ opt_filter_table_list
        | REPLICATE_WILD_DO_TABLE EQ opt_filter_string_list
        | REPLICATE_WILD_IGNORE_TABLE EQ opt_filter_string_list
        | REPLICATE_REWRITE_DB EQ opt_filter_db_pair_list
        ;

opt_filter_db_list:
          '(' ')'
        | '(' filter_db_list ')'
        ;

filter_db_list:
          filter_db_ident
        | filter_db_list ',' filter_db_ident
        ;

filter_db_ident:
          ident
        ;

opt_filter_db_pair_list:
          '(' ')'
        | '(' filter_db_pair_list ')'
        ;

filter_db_pair_list:
          '(' filter_db_ident ',' filter_db_ident ')'
        | filter_db_pair_list ',' '(' filter_db_ident ',' filter_db_ident ')'
        ;

opt_filter_table_list:
          '(' ')'
        | '(' filter_table_list ')'
        ;

filter_table_list:
          filter_table_ident
        | filter_table_list ',' filter_table_ident
        ;

filter_table_ident:
          schema '.' ident
        ;

opt_filter_string_list:
          '(' ')'
        | '(' filter_string_list ')'
        ;

filter_string_list:
          filter_string
        | filter_string_list ',' filter_string
        ;

filter_string:
          filter_wild_db_table_string
        ;

source_defs:
          source_def
        | source_defs ',' source_def
        ;

source_def:
          SOURCE_HOST_SYM EQ TEXT_STRING_sys_nonewline
        | NETWORK_NAMESPACE_SYM EQ TEXT_STRING_sys_nonewline
        | SOURCE_BIND_SYM EQ TEXT_STRING_sys_nonewline
        | SOURCE_USER_SYM EQ TEXT_STRING_sys_nonewline
        | SOURCE_PASSWORD_SYM EQ TEXT_STRING_sys_nonewline
        | SOURCE_PORT_SYM EQ ulong_num
        | SOURCE_CONNECT_RETRY_SYM EQ ulong_num
        | SOURCE_RETRY_COUNT_SYM EQ ulong_num
        | SOURCE_DELAY_SYM EQ ulong_num
        | SOURCE_SSL_SYM EQ ulong_num
        | SOURCE_SSL_CA_SYM EQ TEXT_STRING_sys_nonewline
        | SOURCE_SSL_CAPATH_SYM EQ TEXT_STRING_sys_nonewline
        | SOURCE_TLS_VERSION_SYM EQ TEXT_STRING_sys_nonewline
        | SOURCE_TLS_CIPHERSUITES_SYM EQ source_tls_ciphersuites_def
        | SOURCE_SSL_CERT_SYM EQ TEXT_STRING_sys_nonewline
        | SOURCE_SSL_CIPHER_SYM EQ TEXT_STRING_sys_nonewline
        | SOURCE_SSL_KEY_SYM EQ TEXT_STRING_sys_nonewline
        | SOURCE_SSL_VERIFY_SERVER_CERT_SYM EQ ulong_num
        | SOURCE_SSL_CRL_SYM EQ TEXT_STRING_sys_nonewline
        | SOURCE_SSL_CRLPATH_SYM EQ TEXT_STRING_sys_nonewline
        | SOURCE_PUBLIC_KEY_PATH_SYM EQ TEXT_STRING_sys_nonewline
        | GET_SOURCE_PUBLIC_KEY_SYM EQ ulong_num
        | SOURCE_HEARTBEAT_PERIOD_SYM EQ NUM_literal
        | IGNORE_SERVER_IDS_SYM EQ '(' ignore_server_id_list ')'
        | SOURCE_COMPRESSION_ALGORITHM_SYM EQ TEXT_STRING_sys
        | SOURCE_ZSTD_COMPRESSION_LEVEL_SYM EQ ulong_num
        | SOURCE_AUTO_POSITION_SYM EQ ulong_num
        | PRIVILEGE_CHECKS_USER_SYM EQ privilege_check_def
        | REQUIRE_ROW_FORMAT_SYM EQ ulong_num
        | REQUIRE_TABLE_PRIMARY_KEY_CHECK_SYM EQ table_primary_key_check_def
        | SOURCE_CONNECTION_AUTO_FAILOVER_SYM EQ real_ulong_num
        | ASSIGN_GTIDS_TO_ANONYMOUS_TRANSACTIONS_SYM EQ assign_gtids_to_anonymous_transactions_def
        | GTID_ONLY_SYM EQ real_ulong_num
        | source_file_def
        ;

ignore_server_id_list:
          %empty
        | ignore_server_id
        | ignore_server_id_list ',' ignore_server_id
        ;

ignore_server_id:
          ulong_num
        ;

privilege_check_def:
          user_ident_or_text
        | NULL_SYM
        ;

table_primary_key_check_def:
          STREAM_SYM
        | ON_SYM
        | OFF_SYM
        | GENERATE_SYM
        ;

assign_gtids_to_anonymous_transactions_def:
          OFF_SYM
        | LOCAL_SYM
        | TEXT_STRING
        ;

source_tls_ciphersuites_def:
          TEXT_STRING_sys_nonewline
        | NULL_SYM
        ;

source_file_def:
          SOURCE_LOG_FILE_SYM EQ TEXT_STRING_sys_nonewline
        | SOURCE_LOG_POS_SYM EQ ulonglong_num
        | RELAY_LOG_FILE_SYM EQ TEXT_STRING_sys_nonewline
        | RELAY_LOG_POS_SYM EQ ulong_num
        ;

opt_channel:
          %empty
        | FOR_SYM CHANNEL_SYM TEXT_STRING_sys_nonewline
        ;

create_table_stmt:
          CREATE opt_temporary_or_external TABLE_SYM opt_if_not_exists table_ident '(' table_element_list ')' opt_create_table_options_etc
        | CREATE opt_temporary_or_external TABLE_SYM opt_if_not_exists table_ident opt_create_table_options_etc
        | CREATE opt_temporary_or_external TABLE_SYM opt_if_not_exists table_ident LIKE table_ident
        | CREATE opt_temporary_or_external TABLE_SYM opt_if_not_exists table_ident '(' LIKE table_ident ')'
        ;

create_role_stmt:
          CREATE ROLE_SYM opt_if_not_exists role_list
        ;

create_resource_group_stmt:
          CREATE RESOURCE_SYM GROUP_SYM ident TYPE_SYM opt_equal resource_group_types opt_resource_group_vcpu_list opt_resource_group_priority opt_resource_group_enable_disable
        ;

create:
          CREATE DATABASE opt_if_not_exists ident {} opt_create_database_options
        | CREATE view_or_trigger_or_sp_or_event
        | CREATE USER opt_if_not_exists create_user_list default_role_clause require_clause connect_options opt_account_lock_password_expire_options opt_user_attribute
        | CREATE LOGFILE_SYM GROUP_SYM ident ADD lg_undofile opt_logfile_group_options
        | CREATE TABLESPACE_SYM ident opt_ts_datafile_name opt_logfile_group_name opt_tablespace_options
        | CREATE UNDO_SYM TABLESPACE_SYM ident ADD ts_datafile opt_undo_tablespace_options
        | CREATE SERVER_SYM ident_or_text FOREIGN DATA_SYM WRAPPER_SYM ident_or_text OPTIONS_SYM '(' server_options_list ')'
        ;

create_srs_stmt:
          CREATE OR_SYM REPLACE_SYM SPATIAL_SYM REFERENCE_SYM SYSTEM_SYM real_ulonglong_num srs_attributes
        | CREATE SPATIAL_SYM REFERENCE_SYM SYSTEM_SYM opt_if_not_exists real_ulonglong_num srs_attributes
        ;

srs_attributes:
          %empty
        | srs_attributes NAME_SYM TEXT_STRING_sys_nonewline
        | srs_attributes DEFINITION_SYM TEXT_STRING_sys_nonewline
        | srs_attributes ORGANIZATION_SYM TEXT_STRING_sys_nonewline IDENTIFIED_SYM BY real_ulonglong_num
        | srs_attributes DESCRIPTION_SYM TEXT_STRING_sys_nonewline
        ;

default_role_clause:
          %empty
        | DEFAULT_SYM ROLE_SYM role_list
        ;

create_index_stmt:
          CREATE opt_unique INDEX_SYM ident opt_index_type_clause ON_SYM table_ident '(' key_list_with_expression ')' opt_index_options opt_index_lock_and_algorithm
        | CREATE FULLTEXT_SYM INDEX_SYM ident ON_SYM table_ident '(' key_list_with_expression ')' opt_fulltext_index_options opt_index_lock_and_algorithm
        | CREATE SPATIAL_SYM INDEX_SYM ident ON_SYM table_ident '(' key_list_with_expression ')' opt_spatial_index_options opt_index_lock_and_algorithm
        ;

server_options_list:
          server_option
        | server_options_list ',' server_option
        ;

server_option:
          USER TEXT_STRING_sys
        | HOST_SYM TEXT_STRING_sys
        | DATABASE TEXT_STRING_sys
        | OWNER_SYM TEXT_STRING_sys
        | PASSWORD TEXT_STRING_sys
        | SOCKET_SYM TEXT_STRING_sys
        | PORT_SYM ulong_num
        ;

event_tail:
          EVENT_SYM opt_if_not_exists sp_name {} ON_SYM SCHEDULE_SYM ev_schedule_time opt_ev_on_completion opt_ev_status opt_ev_comment DO_SYM ev_sql_stmt
        ;

ev_schedule_time:
          EVERY_SYM expr interval {} ev_starts ev_ends
        | AT_SYM expr
        ;

opt_ev_status:
          %empty
        | ENABLE_SYM
        | DISABLE_SYM ON_SYM SLAVE
        | DISABLE_SYM ON_SYM REPLICA_SYM
        | DISABLE_SYM
        ;

ev_starts:
          %empty
        | STARTS_SYM expr
        ;

ev_ends:
          %empty
        | ENDS_SYM expr
        ;

opt_ev_on_completion:
          %empty
        | ev_on_completion
        ;

ev_on_completion:
          ON_SYM COMPLETION_SYM PRESERVE_SYM
        | ON_SYM COMPLETION_SYM NOT_SYM PRESERVE_SYM
        ;

opt_ev_comment:
          %empty
        | COMMENT_SYM TEXT_STRING_sys
        ;

ev_sql_stmt:
          {} ev_sql_stmt_inner
        ;

ev_sql_stmt_inner:
          sp_proc_stmt_statement
        | sp_proc_stmt_return
        | sp_proc_stmt_if
        | case_stmt_specification
        | sp_labeled_block
        | sp_unlabeled_block
        | sp_labeled_control
        | sp_proc_stmt_unlabeled
        | sp_proc_stmt_leave
        | sp_proc_stmt_iterate
        | sp_proc_stmt_open
        | sp_proc_stmt_fetch
        | sp_proc_stmt_close
        ;

sp_name:
          ident '.' ident
        | ident
        ;

sp_a_chistics:
          %empty
        | sp_a_chistics sp_a_chistic
        ;

sp_c_chistics:
          %empty
        | sp_c_chistics sp_c_chistic
        ;

sp_chistic:
          COMMENT_SYM TEXT_STRING_sys
        | LANGUAGE_SYM SQL_SYM
        | LANGUAGE_SYM ident
        | NO_SYM SQL_SYM
        | CONTAINS_SYM SQL_SYM
        | READS_SYM SQL_SYM DATA_SYM
        | MODIFIES_SYM SQL_SYM DATA_SYM
        | sp_suid
        | USING '(' library_list ')'
        ;

sp_a_chistic:
          sp_chistic
        | USING '(' ')'
        ;

sp_c_chistic:
          sp_chistic
        | DETERMINISTIC_SYM
        | not DETERMINISTIC_SYM
        ;

library_list:
          library_list ',' library_name
        | library_name
        ;

library_name:
          sp_name opt_library_alias
        ;

opt_library_alias:
          %empty
        | AS ident
        | ident
        ;

sp_suid:
          SQL_SYM SECURITY_SYM DEFINER_SYM
        | SQL_SYM SECURITY_SYM INVOKER_SYM
        ;

call_stmt:
          CALL_SYM sp_name opt_paren_expr_list
        ;

opt_paren_expr_list:
          %empty
        | '(' opt_expr_list ')'
        ;

sp_fdparam_list:
          %empty
        | sp_fdparams
        ;

sp_fdparams:
          sp_fdparams ',' sp_fdparam
        | sp_fdparam
        ;

sp_fdparam:
          ident type opt_collate
        ;

sp_pdparam_list:
          %empty
        | sp_pdparams
        ;

sp_pdparams:
          sp_pdparams ',' sp_pdparam
        | sp_pdparam
        ;

sp_pdparam:
          sp_opt_inout ident type opt_collate
        ;

sp_opt_inout:
          %empty
        | IN_SYM
        | OUT_SYM
        | INOUT_SYM
        ;

sp_proc_stmts:
          %empty
        | sp_proc_stmts sp_proc_stmt ';'
        ;

sp_proc_stmts1:
          sp_proc_stmt ';'
        | sp_proc_stmts1 sp_proc_stmt ';'
        ;

sp_decls:
          %empty
        | sp_decls sp_decl ';'
        ;

sp_decl:
          DECLARE_SYM sp_decl_idents type opt_collate sp_opt_default
        | DECLARE_SYM ident CONDITION_SYM FOR_SYM sp_cond
        | DECLARE_SYM sp_handler_type HANDLER_SYM FOR_SYM {} sp_hcond_list sp_proc_stmt
        | DECLARE_SYM ident CURSOR_SYM FOR_SYM {} select_stmt
        ;

sp_handler_type:
          EXIT_SYM
        | CONTINUE_SYM
        ;

sp_hcond_list:
          sp_hcond_element
        | sp_hcond_list ',' sp_hcond_element
        ;

sp_hcond_element:
          sp_hcond
        ;

sp_cond:
          ulong_num
        | sqlstate
        ;

sqlstate:
          SQLSTATE_SYM opt_value TEXT_STRING_literal
        ;

opt_value:
          %empty
        | VALUE_SYM
        ;

sp_hcond:
          sp_cond
        | ident
        | SQLWARNING_SYM
        | not FOUND_SYM
        | SQLEXCEPTION_SYM
        ;

signal_stmt:
          SIGNAL_SYM signal_value opt_set_signal_information
        ;

signal_value:
          ident
        | sqlstate
        ;

opt_signal_value:
          %empty
        | signal_value
        ;

opt_set_signal_information:
          %empty
        | SET_SYM signal_information_item_list
        ;

signal_information_item_list:
          signal_condition_information_item_name EQ signal_allowed_expr
        | signal_information_item_list ',' signal_condition_information_item_name EQ signal_allowed_expr
        ;

signal_allowed_expr:
          literal_or_null
        | rvalue_system_or_user_variable
        | simple_ident
        ;

signal_condition_information_item_name:
          CLASS_ORIGIN_SYM
        | SUBCLASS_ORIGIN_SYM
        | CONSTRAINT_CATALOG_SYM
        | CONSTRAINT_SCHEMA_SYM
        | CONSTRAINT_NAME_SYM
        | CATALOG_NAME_SYM
        | SCHEMA_NAME_SYM
        | TABLE_NAME_SYM
        | COLUMN_NAME_SYM
        | CURSOR_NAME_SYM
        | MESSAGE_TEXT_SYM
        | MYSQL_ERRNO_SYM
        ;

resignal_stmt:
          RESIGNAL_SYM opt_signal_value opt_set_signal_information
        ;

get_diagnostics:
          GET_SYM which_area DIAGNOSTICS_SYM diagnostics_information
        ;

which_area:
          %empty
        | CURRENT_SYM
        | STACKED_SYM
        ;

diagnostics_information:
          statement_information
        | CONDITION_SYM condition_number condition_information
        ;

statement_information:
          statement_information_item
        | statement_information ',' statement_information_item
        ;

statement_information_item:
          simple_target_specification EQ statement_information_item_name
        ;

simple_target_specification:
          ident
        | '@' ident_or_text
        ;

statement_information_item_name:
          NUMBER_SYM
        | ROW_COUNT_SYM
        ;

condition_number:
          signal_allowed_expr
        ;

condition_information:
          condition_information_item
        | condition_information ',' condition_information_item
        ;

condition_information_item:
          simple_target_specification EQ condition_information_item_name
        ;

condition_information_item_name:
          CLASS_ORIGIN_SYM
        | SUBCLASS_ORIGIN_SYM
        | CONSTRAINT_CATALOG_SYM
        | CONSTRAINT_SCHEMA_SYM
        | CONSTRAINT_NAME_SYM
        | CATALOG_NAME_SYM
        | SCHEMA_NAME_SYM
        | TABLE_NAME_SYM
        | COLUMN_NAME_SYM
        | CURSOR_NAME_SYM
        | MESSAGE_TEXT_SYM
        | MYSQL_ERRNO_SYM
        | RETURNED_SQLSTATE_SYM
        ;

sp_decl_idents:
          ident
        | sp_decl_idents ',' ident
        ;

sp_opt_default:
          %empty
        | DEFAULT_SYM expr
        ;

sp_proc_stmt:
          sp_proc_stmt_statement
        | sp_proc_stmt_return
        | sp_proc_stmt_if
        | case_stmt_specification
        | sp_labeled_block
        | sp_unlabeled_block
        | sp_labeled_control
        | sp_proc_stmt_unlabeled
        | sp_proc_stmt_leave
        | sp_proc_stmt_iterate
        | sp_proc_stmt_open
        | sp_proc_stmt_fetch
        | sp_proc_stmt_close
        ;

sp_proc_stmt_if:
          IF {} sp_if END IF
        ;

sp_proc_stmt_statement:
          {} simple_statement
        ;

sp_proc_stmt_return:
          RETURN_SYM {} expr
        ;

sp_proc_stmt_unlabeled:
          {} sp_unlabeled_control
        ;

sp_proc_stmt_leave:
          LEAVE_SYM label_ident
        ;

sp_proc_stmt_iterate:
          ITERATE_SYM label_ident
        ;

sp_proc_stmt_open:
          OPEN_SYM ident
        ;

sp_proc_stmt_fetch:
          FETCH_SYM sp_opt_fetch_noise ident INTO {} sp_fetch_list
        ;

sp_proc_stmt_close:
          CLOSE_SYM ident
        ;

sp_opt_fetch_noise:
          %empty
        | NEXT_SYM FROM
        | FROM
        ;

sp_fetch_list:
          ident
        | sp_fetch_list ',' ident
        ;

sp_if:
          {} expr {} THEN_SYM sp_proc_stmts1 {} sp_elseifs
        ;

sp_elseifs:
          %empty
        | ELSEIF_SYM sp_if
        | ELSE sp_proc_stmts1
        ;

case_stmt_specification:
          simple_case_stmt
        | searched_case_stmt
        ;

simple_case_stmt:
          CASE_SYM {} expr {} simple_when_clause_list else_clause_opt END CASE_SYM
        ;

searched_case_stmt:
          CASE_SYM {} searched_when_clause_list else_clause_opt END CASE_SYM
        ;

simple_when_clause_list:
          simple_when_clause
        | simple_when_clause_list simple_when_clause
        ;

searched_when_clause_list:
          searched_when_clause
        | searched_when_clause_list searched_when_clause
        ;

simple_when_clause:
          WHEN_SYM {} expr {} THEN_SYM sp_proc_stmts1
        ;

searched_when_clause:
          WHEN_SYM {} expr {} THEN_SYM sp_proc_stmts1
        ;

else_clause_opt:
          %empty
        | ELSE sp_proc_stmts1
        ;

sp_labeled_control:
          label_ident ':' {} sp_unlabeled_control sp_opt_label
        ;

sp_opt_label:
          %empty
        | label_ident
        ;

sp_labeled_block:
          label_ident ':' {} sp_block_content sp_opt_label
        ;

sp_unlabeled_block:
          {} sp_block_content
        ;

sp_block_content:
          BEGIN_SYM {} sp_decls sp_proc_stmts END
        ;

sp_unlabeled_control:
          LOOP_SYM sp_proc_stmts1 END LOOP_SYM
        | WHILE_SYM {} expr {} DO_SYM sp_proc_stmts1 END WHILE_SYM
        | REPEAT_SYM sp_proc_stmts1 UNTIL_SYM {} expr {} END REPEAT_SYM
        ;

trg_action_time:
          BEFORE_SYM
        | AFTER_SYM
        ;

trg_event:
          INSERT_SYM
        | UPDATE_SYM
        | DELETE_SYM
        ;

opt_ts_datafile_name:
          %empty
        | ADD ts_datafile
        ;

opt_logfile_group_name:
          %empty
        | USE_SYM LOGFILE_SYM GROUP_SYM ident
        ;

opt_tablespace_options:
          %empty
        | tablespace_option_list
        ;

tablespace_option_list:
          tablespace_option
        | tablespace_option_list opt_comma tablespace_option
        ;

tablespace_option:
          ts_option_initial_size
        | ts_option_autoextend_size
        | ts_option_max_size
        | ts_option_extent_size
        | ts_option_nodegroup
        | ts_option_engine
        | ts_option_wait
        | ts_option_comment
        | ts_option_file_block_size
        | ts_option_encryption
        | ts_option_engine_attribute
        ;

opt_alter_tablespace_options:
          %empty
        | alter_tablespace_option_list
        ;

alter_tablespace_option_list:
          alter_tablespace_option
        | alter_tablespace_option_list opt_comma alter_tablespace_option
        ;

alter_tablespace_option:
          ts_option_initial_size
        | ts_option_autoextend_size
        | ts_option_max_size
        | ts_option_engine
        | ts_option_wait
        | ts_option_encryption
        | ts_option_engine_attribute
        ;

opt_undo_tablespace_options:
          %empty
        | undo_tablespace_option_list
        ;

undo_tablespace_option_list:
          undo_tablespace_option
        | undo_tablespace_option_list opt_comma undo_tablespace_option
        ;

undo_tablespace_option:
          ts_option_engine
        ;

opt_logfile_group_options:
          %empty
        | logfile_group_option_list
        ;

logfile_group_option_list:
          logfile_group_option
        | logfile_group_option_list opt_comma logfile_group_option
        ;

logfile_group_option:
          ts_option_initial_size
        | ts_option_undo_buffer_size
        | ts_option_redo_buffer_size
        | ts_option_nodegroup
        | ts_option_engine
        | ts_option_wait
        | ts_option_comment
        ;

opt_alter_logfile_group_options:
          %empty
        | alter_logfile_group_option_list
        ;

alter_logfile_group_option_list:
          alter_logfile_group_option
        | alter_logfile_group_option_list opt_comma alter_logfile_group_option
        ;

alter_logfile_group_option:
          ts_option_initial_size
        | ts_option_engine
        | ts_option_wait
        ;

ts_datafile:
          DATAFILE_SYM TEXT_STRING_sys
        ;

undo_tablespace_state:
          ACTIVE_SYM
        | INACTIVE_SYM
        ;

lg_undofile:
          UNDOFILE_SYM TEXT_STRING_sys
        ;

ts_option_initial_size:
          INITIAL_SIZE_SYM opt_equal size_number
        ;

ts_option_autoextend_size:
          option_autoextend_size
        ;

option_autoextend_size:
          AUTOEXTEND_SIZE_SYM opt_equal size_number
        ;

ts_option_max_size:
          MAX_SIZE_SYM opt_equal size_number
        ;

ts_option_extent_size:
          EXTENT_SIZE_SYM opt_equal size_number
        ;

ts_option_undo_buffer_size:
          UNDO_BUFFER_SIZE_SYM opt_equal size_number
        ;

ts_option_redo_buffer_size:
          REDO_BUFFER_SIZE_SYM opt_equal size_number
        ;

ts_option_nodegroup:
          NODEGROUP_SYM opt_equal real_ulong_num
        ;

ts_option_comment:
          COMMENT_SYM opt_equal TEXT_STRING_sys
        ;

ts_option_engine:
          opt_storage ENGINE_SYM opt_equal ident_or_text
        ;

ts_option_file_block_size:
          FILE_BLOCK_SIZE_SYM opt_equal size_number
        ;

ts_option_wait:
          WAIT_SYM
        | NO_WAIT_SYM
        ;

ts_option_encryption:
          ENCRYPTION_SYM opt_equal TEXT_STRING_sys
        ;

ts_option_engine_attribute:
          ENGINE_ATTRIBUTE_SYM opt_equal json_attribute
        ;

size_number:
          real_ulonglong_num
        | IDENT_sys
        ;

opt_create_table_options_etc:
          create_table_options opt_create_partitioning_etc
        | opt_create_partitioning_etc
        ;

opt_create_partitioning_etc:
          partition_clause opt_duplicate_as_qe
        | opt_duplicate_as_qe
        ;

opt_duplicate_as_qe:
          %empty
        | duplicate as_create_query_expression
        | as_create_query_expression
        ;

as_create_query_expression:
          AS query_expression_with_opt_locking_clauses
        | query_expression_with_opt_locking_clauses
        ;

partition_clause:
          PARTITION_SYM BY part_type_def opt_num_parts opt_sub_part opt_part_defs
        ;

part_type_def:
          opt_linear KEY_SYM opt_key_algo '(' opt_name_list ')'
        | opt_linear HASH_SYM '(' bit_expr ')'
        | RANGE_SYM '(' bit_expr ')'
        | RANGE_SYM COLUMNS '(' name_list ')'
        | LIST_SYM '(' bit_expr ')'
        | LIST_SYM COLUMNS '(' name_list ')'
        ;

opt_linear:
          %empty
        | LINEAR_SYM
        ;

opt_key_algo:
          %empty
        | ALGORITHM_SYM EQ real_ulong_num
        ;

opt_num_parts:
          %empty
        | PARTITIONS_SYM real_ulong_num
        ;

opt_sub_part:
          %empty
        | SUBPARTITION_SYM BY opt_linear HASH_SYM '(' bit_expr ')' opt_num_subparts
        | SUBPARTITION_SYM BY opt_linear KEY_SYM opt_key_algo '(' name_list ')' opt_num_subparts
        ;

opt_name_list:
          %empty
        | name_list
        ;

name_list:
          ident
        | name_list ',' ident
        ;

opt_num_subparts:
          %empty
        | SUBPARTITIONS_SYM real_ulong_num
        ;

opt_part_defs:
          %empty
        | '(' part_def_list ')'
        ;

part_def_list:
          part_definition
        | part_def_list ',' part_definition
        ;

part_definition:
          PARTITION_SYM ident opt_part_values opt_part_options opt_sub_partition
        ;

opt_part_values:
          %empty
        | VALUES LESS_SYM THAN_SYM part_func_max
        | VALUES IN_SYM part_values_in
        ;

part_func_max:
          MAX_VALUE_SYM
        | part_value_item_list_paren
        ;

part_values_in:
          part_value_item_list_paren
        | '(' part_value_list ')'
        ;

part_value_list:
          part_value_item_list_paren
        | part_value_list ',' part_value_item_list_paren
        ;

part_value_item_list_paren:
          '(' {} part_value_item_list ')'
        ;

part_value_item_list:
          part_value_item
        | part_value_item_list ',' part_value_item
        ;

part_value_item:
          MAX_VALUE_SYM
        | bit_expr
        ;

opt_sub_partition:
          %empty
        | '(' sub_part_list ')'
        ;

sub_part_list:
          sub_part_definition
        | sub_part_list ',' sub_part_definition
        ;

sub_part_definition:
          SUBPARTITION_SYM ident_or_text opt_part_options
        ;

opt_part_options:
          %empty
        | part_option_list
        ;

part_option_list:
          part_option_list part_option
        | part_option
        ;

part_option:
          TABLESPACE_SYM opt_equal ident
        | opt_storage ENGINE_SYM opt_equal ident_or_text
        | NODEGROUP_SYM opt_equal real_ulong_num
        | MAX_ROWS opt_equal real_ulonglong_num
        | MIN_ROWS opt_equal real_ulonglong_num
        | DATA_SYM DIRECTORY_SYM opt_equal TEXT_STRING_sys
        | INDEX_SYM DIRECTORY_SYM opt_equal TEXT_STRING_sys
        | COMMENT_SYM opt_equal TEXT_STRING_sys
        ;

alter_database_options:
          alter_database_option
        | alter_database_options alter_database_option
        ;

alter_database_option:
          create_database_option
        | READ_SYM ONLY_SYM opt_equal ternary_option
        ;

opt_create_database_options:
          %empty
        | create_database_options
        ;

create_database_options:
          create_database_option
        | create_database_options create_database_option
        ;

create_database_option:
          default_collation
        | default_charset
        | default_encryption
        ;

opt_if_not_exists:
          %empty
        | IF not EXISTS
        ;

create_table_options_space_separated:
          create_table_option
        | create_table_options_space_separated create_table_option
        ;

create_table_options:
          create_table_option
        | create_table_options opt_comma create_table_option
        ;

opt_comma:
          %empty
        | ','
        ;

create_table_option:
          ENGINE_SYM opt_equal ident_or_text
        | SECONDARY_ENGINE_SYM opt_equal NULL_SYM
        | SECONDARY_ENGINE_SYM opt_equal ident_or_text
        | MAX_ROWS opt_equal ulonglong_num
        | MIN_ROWS opt_equal ulonglong_num
        | AVG_ROW_LENGTH opt_equal ulonglong_num
        | PASSWORD opt_equal TEXT_STRING_sys
        | COMMENT_SYM opt_equal TEXT_STRING_sys
        | COMPRESSION_SYM opt_equal TEXT_STRING_sys
        | ENCRYPTION_SYM opt_equal TEXT_STRING_sys
        | AUTO_INC opt_equal ulonglong_num
        | PACK_KEYS_SYM opt_equal ternary_option
        | STATS_AUTO_RECALC_SYM opt_equal ternary_option
        | STATS_PERSISTENT_SYM opt_equal ternary_option
        | STATS_SAMPLE_PAGES_SYM opt_equal ulong_num
        | STATS_SAMPLE_PAGES_SYM opt_equal DEFAULT_SYM
        | CHECKSUM_SYM opt_equal ulong_num
        | TABLE_CHECKSUM_SYM opt_equal ulong_num
        | DELAY_KEY_WRITE_SYM opt_equal ulong_num
        | ROW_FORMAT_SYM opt_equal row_types
        | UNION_SYM opt_equal '(' opt_table_list ')'
        | default_charset
        | default_collation
        | INSERT_METHOD opt_equal merge_insert_types
        | DATA_SYM DIRECTORY_SYM opt_equal TEXT_STRING_sys
        | INDEX_SYM DIRECTORY_SYM opt_equal TEXT_STRING_sys
        | TABLESPACE_SYM opt_equal ident
        | STORAGE_SYM DISK_SYM
        | STORAGE_SYM MEMORY_SYM
        | CONNECTION_SYM opt_equal TEXT_STRING_sys
        | KEY_BLOCK_SIZE opt_equal ulonglong_num
        | START_SYM TRANSACTION_SYM
        | ENGINE_ATTRIBUTE_SYM opt_equal json_attribute
        | SECONDARY_ENGINE_ATTRIBUTE_SYM opt_equal json_attribute
        | option_autoextend_size
        | FILE_FORMAT_SYM opt_equal '(' opt_outfile_file_info opt_field_term opt_line_term opt_ignore_lines ')'
        | FILES_SYM opt_equal '(' external_files ')'
        | ALLOW_MISSING_FILES_SYM opt_equal ternary_option
        | VERIFY_KEY_CONSTRAINTS_SYM opt_equal ternary_option
        | STRICT_LOAD_SYM opt_equal ternary_option
        | AUTO_REFRESH_SYM opt_equal ternary_option
        | AUTO_REFRESH_SOURCE_SYM opt_equal NONE_SYM
        | AUTO_REFRESH_SOURCE_SYM opt_equal TEXT_STRING_sys
        ;

external_files:
          external_files ',' file_attributes
        | file_attributes
        ;

file_attributes:
          file_attributes file_attribute
        | file_attribute
        ;

file_attribute:
          URL_SYM opt_equal text_string
        | URI_SYM opt_equal text_string
        | FILE_NAME_SYM opt_equal text_string
        | FILE_PATTERN_SYM opt_equal text_string
        | FILE_PREFIX_SYM opt_equal text_string
        | ALLOW_MISSING_FILES_SYM opt_equal ternary_option
        | STRICT_LOAD_SYM opt_equal ternary_option
        ;

ternary_option:
          ulong_num
        | DEFAULT_SYM
        ;

default_charset:
          opt_default character_set opt_equal charset_name
        ;

default_collation:
          opt_default COLLATE_SYM opt_equal collation_name
        ;

default_encryption:
          opt_default ENCRYPTION_SYM opt_equal TEXT_STRING_sys
        ;

row_types:
          DEFAULT_SYM
        | FIXED_SYM
        | DYNAMIC_SYM
        | COMPRESSED_SYM
        | REDUNDANT_SYM
        | COMPACT_SYM
        ;

merge_insert_types:
          NO_SYM
        | FIRST_SYM
        | LAST_SYM
        ;

udf_type:
          STRING_SYM
        | REAL_SYM
        | DECIMAL_SYM
        | INT_SYM
        ;

table_element_list:
          table_element
        | table_element_list ',' table_element
        ;

table_element:
          column_def
        | table_constraint_def
        ;

column_def:
          ident field_def opt_references
        ;

opt_references:
          %empty
        | references
        ;

table_constraint_def:
          key_or_index opt_index_name_and_type '(' key_list_with_expression ')' opt_index_options
        | FULLTEXT_SYM opt_key_or_index opt_ident '(' key_list_with_expression ')' opt_fulltext_index_options
        | SPATIAL_SYM opt_key_or_index opt_ident '(' key_list_with_expression ')' opt_spatial_index_options
        | opt_constraint_name constraint_key_type opt_index_name_and_type '(' key_list_with_expression ')' opt_index_options
        | opt_constraint_name FOREIGN KEY_SYM opt_ident '(' key_list ')' references
        | opt_constraint_name check_constraint opt_constraint_enforcement
        ;

check_constraint:
          CHECK_SYM '(' expr ')'
        ;

opt_constraint_name:
          %empty
        | CONSTRAINT opt_ident
        ;

opt_not:
          %empty
        | NOT_SYM
        ;

opt_constraint_enforcement:
          %empty
        | constraint_enforcement
        ;

constraint_enforcement:
          opt_not ENFORCED_SYM
        ;

field_def:
          type opt_column_attribute_list
        | type opt_collate opt_generated_always AS '(' expr ')' opt_stored_attribute opt_column_attribute_list
        ;

opt_generated_always:
          %empty
        | GENERATED ALWAYS_SYM
        ;

opt_stored_attribute:
          %empty
        | VIRTUAL_SYM
        | STORED_SYM
        ;

type:
          int_type opt_field_length field_options
        | real_type opt_precision field_options
        | numeric_type float_options field_options
        | BIT_SYM %prec KEYWORD_USED_AS_KEYWORD
        | BIT_SYM field_length
        | BOOL_SYM
        | BOOLEAN_SYM
        | CHAR_SYM field_length opt_charset_with_opt_binary
        | CHAR_SYM opt_charset_with_opt_binary
        | nchar field_length opt_bin_mod
        | nchar opt_bin_mod
        | BINARY_SYM field_length
        | BINARY_SYM
        | varchar field_length opt_charset_with_opt_binary
        | nvarchar field_length opt_bin_mod
        | VARBINARY_SYM field_length
        | VECTOR_SYM opt_field_length
        | YEAR_SYM opt_field_length field_options
        | DATE_SYM
        | TIME_SYM type_datetime_precision
        | TIMESTAMP_SYM type_datetime_precision
        | DATETIME_SYM type_datetime_precision
        | TINYBLOB_SYM
        | BLOB_SYM opt_field_length
        | spatial_type
        | MEDIUMBLOB_SYM
        | LONGBLOB_SYM
        | LONG_SYM VARBINARY_SYM
        | LONG_SYM varchar opt_charset_with_opt_binary
        | TINYTEXT_SYN opt_charset_with_opt_binary
        | TEXT_SYM opt_field_length opt_charset_with_opt_binary
        | MEDIUMTEXT_SYM opt_charset_with_opt_binary
        | LONGTEXT_SYM opt_charset_with_opt_binary
        | ENUM_SYM '(' string_list ')' opt_charset_with_opt_binary
        | SET_SYM '(' string_list ')' opt_charset_with_opt_binary
        | LONG_SYM opt_charset_with_opt_binary
        | SERIAL_SYM
        | JSON_SYM
        ;

spatial_type:
          GEOMETRY_SYM
        | GEOMETRYCOLLECTION_SYM
        | POINT_SYM
        | MULTIPOINT_SYM
        | LINESTRING_SYM
        | MULTILINESTRING_SYM
        | POLYGON_SYM
        | MULTIPOLYGON_SYM
        ;

nchar:
          NCHAR_SYM
        | NATIONAL_SYM CHAR_SYM
        ;

varchar:
          CHAR_SYM VARYING
        | VARCHAR_SYM
        ;

nvarchar:
          NATIONAL_SYM VARCHAR_SYM
        | NVARCHAR_SYM
        | NCHAR_SYM VARCHAR_SYM
        | NATIONAL_SYM CHAR_SYM VARYING
        | NCHAR_SYM VARYING
        ;

int_type:
          INT_SYM
        | TINYINT_SYM
        | SMALLINT_SYM
        | MEDIUMINT_SYM
        | BIGINT_SYM
        ;

real_type:
          REAL_SYM
        | DOUBLE_SYM opt_PRECISION
        ;

opt_PRECISION:
          %empty
        | PRECISION
        ;

numeric_type:
          FLOAT_SYM
        | DECIMAL_SYM
        | NUMERIC_SYM
        | FIXED_SYM
        ;

standard_float_options:
          %empty
        | field_length
        ;

float_options:
          %empty
        | field_length
        | precision
        ;

precision:
          '(' NUM ',' NUM ')'
        ;

type_datetime_precision:
          %empty
        | '(' NUM ')'
        ;

func_datetime_precision:
          %empty
        | '(' ')'
        | '(' NUM ')'
        ;

field_options:
          %empty
        | field_opt_list
        ;

field_opt_list:
          field_opt_list field_option
        | field_option
        ;

field_option:
          SIGNED_SYM
        | UNSIGNED_SYM
        | ZEROFILL_SYM
        ;

field_length:
          '(' LONG_NUM ')'
        | '(' ULONGLONG_NUM ')'
        | '(' DECIMAL_NUM ')'
        | '(' NUM ')'
        ;

opt_field_length:
          %empty %prec PREFER_PARENTHESES
        | field_length
        ;

opt_precision:
          %empty
        | precision
        ;

opt_column_attribute_list:
          %empty
        | column_attribute_list
        ;

column_attribute_list:
          column_attribute_list column_attribute
        | column_attribute
        ;

column_attribute:
          NULL_SYM
        | not NULL_SYM
        | not SECONDARY_SYM
        | DEFAULT_SYM now_or_signed_literal
        | DEFAULT_SYM '(' expr ')'
        | MASKING_SYM POLICY_SYM ident
        | ON_SYM UPDATE_SYM now
        | AUTO_INC
        | SERIAL_SYM DEFAULT_SYM VALUE_SYM
        | opt_primary KEY_SYM
        | UNIQUE_SYM
        | UNIQUE_SYM KEY_SYM
        | COMMENT_SYM TEXT_STRING_sys
        | COLLATE_SYM collation_name
        | COLUMN_FORMAT_SYM column_format
        | STORAGE_SYM storage_media
        | SRID_SYM real_ulonglong_num
        | opt_constraint_name check_constraint
        | constraint_enforcement
        | ENGINE_ATTRIBUTE_SYM opt_equal json_attribute
        | SECONDARY_ENGINE_ATTRIBUTE_SYM opt_equal json_attribute
        | EXTERNAL_FORMAT_SYM TEXT_STRING_sys
        | visibility
        ;

column_format:
          DEFAULT_SYM
        | FIXED_SYM
        | DYNAMIC_SYM
        ;

storage_media:
          DEFAULT_SYM
        | DISK_SYM
        | MEMORY_SYM
        ;

now:
          NOW_SYM func_datetime_precision
        ;

now_or_signed_literal:
          now
        | signed_literal_or_null
        ;

character_set:
          CHAR_SYM SET_SYM
        | CHARSET
        ;

charset_name:
          ident_or_text
        | BINARY_SYM
        ;

opt_load_data_charset:
          %empty
        | character_set charset_name
        ;

old_or_new_charset_name:
          ident_or_text
        | BINARY_SYM
        ;

old_or_new_charset_name_or_default:
          old_or_new_charset_name
        | DEFAULT_SYM
        ;

collation_name:
          ident_or_text
        | BINARY_SYM
        ;

opt_collate:
          %empty
        | COLLATE_SYM collation_name
        ;

opt_default:
          %empty
        | DEFAULT_SYM
        ;

ascii:
          ASCII_SYM
        | BINARY_SYM ASCII_SYM
        | ASCII_SYM BINARY_SYM
        ;

unicode:
          UNICODE_SYM
        | UNICODE_SYM BINARY_SYM
        | BINARY_SYM UNICODE_SYM
        ;

opt_charset_with_opt_binary:
          %empty
        | ascii
        | unicode
        | BYTE_SYM
        | character_set charset_name opt_bin_mod
        | BINARY_SYM
        | BINARY_SYM character_set charset_name
        ;

opt_bin_mod:
          %empty
        | BINARY_SYM
        ;

ws_num_codepoints:
          '(' real_ulong_num {} ')'
        ;

opt_primary:
          %empty
        | PRIMARY_SYM
        ;

references:
          REFERENCES table_ident opt_ref_list opt_match_clause opt_on_update_delete
        ;

opt_ref_list:
          %empty
        | '(' reference_list ')'
        ;

reference_list:
          reference_list ',' ident
        | ident
        ;

opt_match_clause:
          %empty
        | MATCH FULL
        | MATCH PARTIAL
        | MATCH SIMPLE_SYM
        ;

opt_on_update_delete:
          %empty
        | ON_SYM UPDATE_SYM delete_option
        | ON_SYM DELETE_SYM delete_option
        | ON_SYM UPDATE_SYM delete_option ON_SYM DELETE_SYM delete_option
        | ON_SYM DELETE_SYM delete_option ON_SYM UPDATE_SYM delete_option
        ;

delete_option:
          RESTRICT
        | CASCADE
        | SET_SYM NULL_SYM
        | NO_SYM ACTION
        | SET_SYM DEFAULT_SYM
        ;

constraint_key_type:
          PRIMARY_SYM KEY_SYM
        | UNIQUE_SYM opt_key_or_index
        ;

key_or_index:
          KEY_SYM
        | INDEX_SYM
        ;

opt_key_or_index:
          %empty
        | key_or_index
        ;

keys_or_index:
          KEYS
        | INDEX_SYM
        | INDEXES
        ;

opt_unique:
          %empty
        | UNIQUE_SYM
        ;

opt_fulltext_index_options:
          %empty
        | fulltext_index_options
        ;

fulltext_index_options:
          fulltext_index_option
        | fulltext_index_options fulltext_index_option
        ;

fulltext_index_option:
          common_index_option
        | WITH PARSER_SYM IDENT_sys
        ;

opt_spatial_index_options:
          %empty
        | spatial_index_options
        ;

spatial_index_options:
          spatial_index_option
        | spatial_index_options spatial_index_option
        ;

spatial_index_option:
          common_index_option
        ;

opt_index_options:
          %empty
        | index_options
        ;

index_options:
          index_option
        | index_options index_option
        ;

index_option:
          common_index_option
        | index_type_clause
        ;

common_index_option:
          KEY_BLOCK_SIZE opt_equal ulong_num
        | COMMENT_SYM TEXT_STRING_sys
        | visibility
        | ENGINE_ATTRIBUTE_SYM opt_equal json_attribute
        | SECONDARY_ENGINE_ATTRIBUTE_SYM opt_equal json_attribute
        ;

opt_index_name_and_type:
          opt_ident
        | opt_ident USING index_type
        | ident TYPE_SYM index_type
        ;

opt_index_type_clause:
          %empty
        | index_type_clause
        ;

index_type_clause:
          USING index_type
        | TYPE_SYM index_type
        ;

visibility:
          VISIBLE_SYM
        | INVISIBLE_SYM
        ;

index_type:
          BTREE_SYM
        | RTREE_SYM
        | HASH_SYM
        ;

key_list:
          key_list ',' key_part
        | key_part
        ;

key_part:
          ident opt_ordering_direction
        | ident '(' NUM ')' opt_ordering_direction
        ;

key_list_with_expression:
          key_list_with_expression ',' key_part_with_expression
        | key_part_with_expression
        ;

key_part_with_expression:
          key_part
        | '(' expr ')' opt_ordering_direction
        ;

opt_ident:
          %empty
        | ident
        ;

string_list:
          text_string
        | string_list ',' text_string
        ;

alter_table_stmt:
          ALTER TABLE_SYM table_ident opt_alter_table_actions
        | ALTER TABLE_SYM table_ident standalone_alter_table_action
        ;

alter_database_stmt:
          ALTER DATABASE ident_or_empty {} alter_database_options
        ;

alter_procedure_stmt:
          ALTER PROCEDURE_SYM sp_name {} sp_a_chistics
        ;

alter_function_stmt:
          ALTER FUNCTION_SYM sp_name {} sp_a_chistics
        ;

alter_library_stmt:
          ALTER LIBRARY_SYM sp_name COMMENT_SYM TEXT_STRING_sys
        ;

alter_view_stmt:
          ALTER view_algorithm_or_materialization definer_opt {} view_tail
        | ALTER definer_opt {} view_tail
        ;

alter_event_stmt:
          ALTER definer_opt EVENT_SYM sp_name {} ev_alter_on_schedule_completion opt_ev_rename_to opt_ev_status opt_ev_comment opt_ev_sql_stmt
        ;

alter_logfile_stmt:
          ALTER LOGFILE_SYM GROUP_SYM ident ADD lg_undofile opt_alter_logfile_group_options
        ;

alter_tablespace_stmt:
          ALTER TABLESPACE_SYM ident ADD ts_datafile opt_alter_tablespace_options
        | ALTER TABLESPACE_SYM ident DROP ts_datafile opt_alter_tablespace_options
        | ALTER TABLESPACE_SYM ident RENAME TO_SYM ident
        | ALTER TABLESPACE_SYM ident alter_tablespace_option_list
        ;

alter_undo_tablespace_stmt:
          ALTER UNDO_SYM TABLESPACE_SYM ident SET_SYM undo_tablespace_state opt_undo_tablespace_options
        ;

alter_server_stmt:
          ALTER SERVER_SYM ident_or_text OPTIONS_SYM '(' server_options_list ')'
        ;

alter_user_stmt:
          alter_user_command alter_user_list require_clause connect_options opt_account_lock_password_expire_options opt_user_attribute
        | alter_user_command user_func identified_by_random_password opt_replace_password opt_retain_current_password
        | alter_user_command user_func identified_by_password opt_replace_password opt_retain_current_password
        | alter_user_command user_func DISCARD_SYM OLD_SYM PASSWORD
        | alter_user_command user DEFAULT_SYM ROLE_SYM ALL
        | alter_user_command user DEFAULT_SYM ROLE_SYM NONE_SYM
        | alter_user_command user DEFAULT_SYM ROLE_SYM role_list
        | alter_user_command user opt_user_registration
        | alter_user_command user_func opt_user_registration
        ;

opt_replace_password:
          %empty
        | REPLACE_SYM TEXT_STRING_password
        ;

alter_resource_group_stmt:
          ALTER RESOURCE_SYM GROUP_SYM ident opt_resource_group_vcpu_list opt_resource_group_priority opt_resource_group_enable_disable opt_force
        ;

alter_user_command:
          ALTER USER if_exists
        ;

opt_user_attribute:
          %empty
        | ATTRIBUTE_SYM TEXT_STRING_literal
        | COMMENT_SYM TEXT_STRING_literal
        ;

opt_account_lock_password_expire_options:
          %empty
        | opt_account_lock_password_expire_option_list
        ;

opt_account_lock_password_expire_option_list:
          opt_account_lock_password_expire_option
        | opt_account_lock_password_expire_option_list opt_account_lock_password_expire_option
        ;

opt_account_lock_password_expire_option:
          ACCOUNT_SYM UNLOCK_SYM
        | ACCOUNT_SYM LOCK_SYM
        | PASSWORD EXPIRE_SYM
        | PASSWORD EXPIRE_SYM INTERVAL_SYM real_ulong_num DAY_SYM
        | PASSWORD EXPIRE_SYM NEVER_SYM
        | PASSWORD EXPIRE_SYM DEFAULT_SYM
        | PASSWORD HISTORY_SYM real_ulong_num
        | PASSWORD HISTORY_SYM DEFAULT_SYM
        | PASSWORD REUSE_SYM INTERVAL_SYM real_ulong_num DAY_SYM
        | PASSWORD REUSE_SYM INTERVAL_SYM DEFAULT_SYM
        | PASSWORD REQUIRE_SYM CURRENT_SYM
        | PASSWORD REQUIRE_SYM CURRENT_SYM DEFAULT_SYM
        | PASSWORD REQUIRE_SYM CURRENT_SYM OPTIONAL_SYM
        | FAILED_LOGIN_ATTEMPTS_SYM real_ulong_num
        | PASSWORD_LOCK_TIME_SYM real_ulong_num
        | PASSWORD_LOCK_TIME_SYM UNBOUNDED_SYM
        ;

connect_options:
          %empty
        | WITH connect_option_list
        ;

connect_option_list:
          connect_option_list connect_option
        | connect_option
        ;

connect_option:
          MAX_QUERIES_PER_HOUR ulong_num
        | MAX_UPDATES_PER_HOUR ulong_num
        | MAX_CONNECTIONS_PER_HOUR ulong_num
        | MAX_USER_CONNECTIONS_SYM ulong_num
        ;

user_func:
          USER '(' ')'
        ;

ev_alter_on_schedule_completion:
          %empty
        | ON_SYM SCHEDULE_SYM ev_schedule_time
        | ev_on_completion
        | ON_SYM SCHEDULE_SYM ev_schedule_time ev_on_completion
        ;

opt_ev_rename_to:
          %empty
        | RENAME TO_SYM sp_name
        ;

opt_ev_sql_stmt:
          %empty
        | DO_SYM ev_sql_stmt
        ;

ident_or_empty:
          %empty
        | ident
        ;

opt_alter_table_actions:
          opt_alter_command_list
        | opt_alter_command_list alter_table_partition_options
        ;

standalone_alter_table_action:
          standalone_alter_commands
        | alter_commands_modifier_list ',' standalone_alter_commands
        ;

alter_table_partition_options:
          partition_clause
        | REMOVE_SYM PARTITIONING_SYM
        ;

opt_alter_command_list:
          %empty
        | alter_commands_modifier_list
        | alter_list
        | alter_commands_modifier_list ',' alter_list
        ;

standalone_alter_commands:
          DISCARD_SYM TABLESPACE_SYM
        | IMPORT TABLESPACE_SYM
        | ADD PARTITION_SYM opt_no_write_to_binlog
        | ADD PARTITION_SYM opt_no_write_to_binlog '(' part_def_list ')'
        | ADD PARTITION_SYM opt_no_write_to_binlog PARTITIONS_SYM real_ulong_num
        | DROP PARTITION_SYM ident_string_list
        | REBUILD_SYM PARTITION_SYM opt_no_write_to_binlog all_or_alt_part_name_list
        | OPTIMIZE PARTITION_SYM opt_no_write_to_binlog all_or_alt_part_name_list
        | ANALYZE_SYM PARTITION_SYM opt_no_write_to_binlog all_or_alt_part_name_list
        | CHECK_SYM PARTITION_SYM all_or_alt_part_name_list opt_mi_check_types
        | REPAIR PARTITION_SYM opt_no_write_to_binlog all_or_alt_part_name_list opt_mi_repair_types
        | COALESCE PARTITION_SYM opt_no_write_to_binlog real_ulong_num
        | TRUNCATE_SYM PARTITION_SYM all_or_alt_part_name_list
        | REORGANIZE_SYM PARTITION_SYM opt_no_write_to_binlog
        | REORGANIZE_SYM PARTITION_SYM opt_no_write_to_binlog ident_string_list INTO '(' part_def_list ')'
        | EXCHANGE_SYM PARTITION_SYM ident WITH TABLE_SYM table_ident opt_with_validation
        | DISCARD_SYM PARTITION_SYM all_or_alt_part_name_list TABLESPACE_SYM
        | IMPORT PARTITION_SYM all_or_alt_part_name_list TABLESPACE_SYM
        | SECONDARY_LOAD_SYM opt_use_partition opt_validation_only opt_guided
        | SECONDARY_UNLOAD_SYM opt_use_partition
        ;

opt_with_validation:
          %empty
        | with_validation
        ;

with_validation:
          WITH VALIDATION_SYM
        | WITHOUT_SYM VALIDATION_SYM
        ;

all_or_alt_part_name_list:
          ALL
        | ident_string_list
        ;

opt_validation_only:
          %empty
        | VALIDATE_SYM opt_validation_row_limit ONLY_SYM
        ;

opt_validation_row_limit:
          %empty
        | int64_literal ROWS_SYM
        | ALL ROWS_SYM
        ;

opt_guided:
          %empty
        | GUIDED_SYM ON_SYM
        | GUIDED_SYM OFF_SYM
        ;

alter_list:
          alter_list_item
        | alter_list ',' alter_list_item
        | alter_list ',' alter_commands_modifier
        | create_table_options_space_separated
        | alter_list ',' create_table_options_space_separated
        ;

alter_commands_modifier_list:
          alter_commands_modifier
        | alter_commands_modifier_list ',' alter_commands_modifier
        ;

alter_list_item:
          ADD opt_column ident field_def opt_references opt_place
        | ADD opt_column '(' table_element_list ')'
        | ADD table_constraint_def
        | CHANGE opt_column ident ident field_def opt_place
        | MODIFY_SYM opt_column ident field_def opt_place
        | DROP opt_column ident opt_restrict
        | DROP FOREIGN KEY_SYM ident
        | DROP PRIMARY_SYM KEY_SYM
        | DROP key_or_index ident
        | DROP CHECK_SYM ident
        | DROP CONSTRAINT ident
        | DISABLE_SYM KEYS
        | ENABLE_SYM KEYS
        | ALTER opt_column ident SET_SYM DEFAULT_SYM signed_literal_or_null
        | ALTER opt_column ident SET_SYM DEFAULT_SYM '(' expr ')'
        | ALTER opt_column ident DROP DEFAULT_SYM
        | ALTER opt_column ident SET_SYM MASKING_SYM POLICY_SYM ident
        | ALTER opt_column ident DROP MASKING_SYM POLICY_SYM
        | ALTER opt_column ident SET_SYM visibility
        | ALTER INDEX_SYM ident visibility
        | ALTER CHECK_SYM ident constraint_enforcement
        | ALTER CONSTRAINT ident constraint_enforcement
        | RENAME opt_to table_ident
        | RENAME key_or_index ident TO_SYM ident
        | RENAME COLUMN_SYM ident TO_SYM ident
        | CONVERT_SYM TO_SYM character_set charset_name opt_collate
        | CONVERT_SYM TO_SYM character_set DEFAULT_SYM opt_collate
        | FORCE_SYM
        | ORDER_SYM BY alter_order_list
        ;

alter_commands_modifier:
          alter_algorithm_option
        | alter_lock_option
        | with_validation
        ;

opt_index_lock_and_algorithm:
          %empty
        | alter_lock_option
        | alter_algorithm_option
        | alter_lock_option alter_algorithm_option
        | alter_algorithm_option alter_lock_option
        ;

alter_algorithm_option:
          ALGORITHM_SYM opt_equal alter_algorithm_option_value
        ;

alter_algorithm_option_value:
          DEFAULT_SYM
        | ident
        ;

alter_lock_option:
          LOCK_SYM opt_equal alter_lock_option_value
        ;

alter_lock_option_value:
          DEFAULT_SYM
        | ident
        ;

opt_column:
          %empty
        | COLUMN_SYM
        ;

opt_ignore:
          %empty
        | IGNORE_SYM
        ;

opt_restrict:
          %empty
        | RESTRICT
        | CASCADE
        ;

opt_place:
          %empty
        | AFTER_SYM ident
        | FIRST_SYM
        ;

opt_to:
          %empty
        | TO_SYM
        | EQ
        | AS
        ;

group_replication:
          group_replication_start opt_group_replication_start_options
        | STOP_SYM GROUP_REPLICATION
        ;

group_replication_start:
          START_SYM GROUP_REPLICATION
        ;

opt_group_replication_start_options:
          %empty
        | group_replication_start_options
        ;

group_replication_start_options:
          group_replication_start_option
        | group_replication_start_options ',' group_replication_start_option
        ;

group_replication_start_option:
          group_replication_user
        | group_replication_password
        | group_replication_plugin_auth
        ;

group_replication_user:
          USER EQ TEXT_STRING_sys_nonewline
        ;

group_replication_password:
          PASSWORD EQ TEXT_STRING_sys_nonewline
        ;

group_replication_plugin_auth:
          DEFAULT_AUTH_SYM EQ TEXT_STRING_sys_nonewline
        ;

stop_replica_stmt:
          STOP_SYM REPLICA_SYM opt_replica_thread_option_list opt_channel
        ;

start_replica_stmt:
          START_SYM REPLICA_SYM opt_replica_thread_option_list {} opt_replica_until opt_user_option opt_password_option opt_default_auth_option opt_plugin_dir_option {} opt_channel
        ;

start:
          START_SYM TRANSACTION_SYM opt_start_transaction_option_list
        ;

opt_start_transaction_option_list:
          %empty
        | start_transaction_option_list
        ;

start_transaction_option_list:
          start_transaction_option
        | start_transaction_option_list ',' start_transaction_option
        ;

start_transaction_option:
          WITH CONSISTENT_SYM SNAPSHOT_SYM
        | READ_SYM ONLY_SYM
        | READ_SYM WRITE_SYM
        ;

opt_user_option:
          %empty
        | USER EQ TEXT_STRING_sys
        ;

opt_password_option:
          %empty
        | PASSWORD EQ TEXT_STRING_sys
        ;

opt_default_auth_option:
          %empty
        | DEFAULT_AUTH_SYM EQ TEXT_STRING_sys
        ;

opt_plugin_dir_option:
          %empty
        | PLUGIN_DIR_SYM EQ TEXT_STRING_sys
        ;

opt_replica_thread_option_list:
          %empty
        | replica_thread_option_list
        ;

replica_thread_option_list:
          replica_thread_option
        | replica_thread_option_list ',' replica_thread_option
        ;

replica_thread_option:
          SQL_THREAD
        | RELAY_THREAD
        ;

opt_replica_until:
          %empty
        | UNTIL_SYM replica_until
        ;

replica_until:
          source_file_def
        | replica_until ',' source_file_def
        | SQL_BEFORE_GTIDS EQ TEXT_STRING_sys
        | SQL_AFTER_GTIDS EQ TEXT_STRING_sys
        | SQL_AFTER_MTS_GAPS
        ;

checksum:
          CHECKSUM_SYM table_or_tables table_list opt_checksum_type
        ;

opt_checksum_type:
          %empty
        | QUICK
        | EXTENDED_SYM
        ;

repair_table_stmt:
          REPAIR opt_no_write_to_binlog table_or_tables table_list opt_mi_repair_types
        ;

opt_mi_repair_types:
          %empty
        | mi_repair_types
        ;

mi_repair_types:
          mi_repair_type
        | mi_repair_types mi_repair_type
        ;

mi_repair_type:
          QUICK
        | EXTENDED_SYM
        | USE_FRM
        ;

analyze_table_stmt:
          ANALYZE_SYM opt_no_write_to_binlog table_or_tables table_list opt_histogram
        ;

opt_histogram_auto_update:
          %empty
        | MANUAL_SYM UPDATE_SYM
        | AUTO_SYM UPDATE_SYM
        ;

opt_histogram_num_buckets:
          %empty
        | WITH NUM BUCKETS_SYM
        ;

opt_histogram_update_param:
          opt_histogram_num_buckets opt_histogram_auto_update
        | USING DATA_SYM TEXT_STRING_literal
        ;

opt_histogram:
          %empty
        | UPDATE_SYM HISTOGRAM_SYM ON_SYM ident_string_list opt_histogram_update_param
        | DROP HISTOGRAM_SYM ON_SYM ident_string_list
        ;

binlog_base64_event:
          BINLOG_SYM TEXT_STRING_sys
        ;

check_table_stmt:
          CHECK_SYM table_or_tables table_list opt_mi_check_types
        ;

opt_mi_check_types:
          %empty
        | mi_check_types
        ;

mi_check_types:
          mi_check_type
        | mi_check_type mi_check_types
        ;

mi_check_type:
          QUICK
        | FAST_SYM
        | MEDIUM_SYM
        | EXTENDED_SYM
        | CHANGED
        | FOR_SYM UPGRADE_SYM
        ;

optimize_table_stmt:
          OPTIMIZE opt_no_write_to_binlog table_or_tables table_list
        ;

opt_no_write_to_binlog:
          %empty
        | NO_WRITE_TO_BINLOG
        | LOCAL_SYM
        ;

rename:
          RENAME table_or_tables {} table_to_table_list
        | RENAME USER rename_list
        ;

rename_list:
          user TO_SYM user
        | rename_list ',' user TO_SYM user
        ;

table_to_table_list:
          table_to_table
        | table_to_table_list ',' table_to_table
        ;

table_to_table:
          table_ident TO_SYM table_ident
        ;

keycache_stmt:
          CACHE_SYM INDEX_SYM keycache_list IN_SYM key_cache_name
        | CACHE_SYM INDEX_SYM table_ident adm_partition opt_cache_key_list IN_SYM key_cache_name
        ;

keycache_list:
          assign_to_keycache
        | keycache_list ',' assign_to_keycache
        ;

assign_to_keycache:
          table_ident opt_cache_key_list
        ;

key_cache_name:
          ident
        | DEFAULT_SYM
        ;

preload_stmt:
          LOAD INDEX_SYM INTO CACHE_SYM table_ident adm_partition opt_cache_key_list opt_ignore_leaves
        | LOAD INDEX_SYM INTO CACHE_SYM preload_list
        ;

preload_list:
          preload_keys
        | preload_list ',' preload_keys
        ;

preload_keys:
          table_ident opt_cache_key_list opt_ignore_leaves
        ;

adm_partition:
          PARTITION_SYM '(' all_or_alt_part_name_list ')'
        ;

opt_cache_key_list:
          %empty
        | key_or_index '(' opt_key_usage_list ')'
        ;

opt_ignore_leaves:
          %empty
        | IGNORE_SYM LEAVES
        ;

select_stmt:
          query_expression
        | query_expression locking_clause_list
        | select_stmt_with_into
        ;

select_stmt_with_into:
          '(' select_stmt_with_into ')'
        | query_expression into_clause
        | query_expression into_clause locking_clause_list
        | query_expression locking_clause_list into_clause
        ;

query_expression:
          query_expression_body opt_order_clause opt_limit_clause
        | with_clause query_expression_body opt_order_clause opt_limit_clause
        ;

query_expression_body:
          query_primary
        | query_expression_parens %prec PREFER_PARENTHESES
        | query_expression_body UNION_SYM union_option query_expression_body
        | query_expression_body EXCEPT_SYM union_option query_expression_body
        | query_expression_body INTERSECT_SYM union_option query_expression_body
        ;

query_expression_parens:
          '(' query_expression_parens ')'
        | '(' query_expression_with_opt_locking_clauses ')'
        ;

query_primary:
          query_specification
        | table_value_constructor
        | explicit_table
        ;

query_specification:
          SELECT_SYM select_options select_item_list into_clause opt_from_clause opt_where_clause opt_group_clause opt_having_clause opt_window_clause opt_qualify_clause
        | SELECT_SYM select_options select_item_list opt_from_clause opt_where_clause opt_group_clause opt_having_clause opt_window_clause opt_qualify_clause
        ;

opt_from_clause:
          %empty %prec EMPTY_FROM_CLAUSE
        | from_clause
        ;

from_clause:
          FROM from_tables
        ;

from_tables:
          DUAL_SYM
        | table_reference_list
        ;

table_reference_list:
          table_reference
        | table_reference_list ',' table_reference
        ;

table_value_constructor:
          VALUES values_row_list
        ;

explicit_table:
          TABLE_SYM table_ident
        ;

select_options:
          %empty
        | select_option_list
        ;

select_option_list:
          select_option_list select_option
        | select_option
        ;

select_option:
          query_spec_option
        | SQL_NO_CACHE_SYM
        ;

locking_clause_list:
          locking_clause_list locking_clause
        | locking_clause
        ;

locking_clause:
          FOR_SYM lock_strength opt_locked_row_action
        | FOR_SYM lock_strength table_locking_list opt_locked_row_action
        | LOCK_SYM IN_SYM SHARE_SYM MODE_SYM
        ;

lock_strength:
          UPDATE_SYM
        | SHARE_SYM
        ;

table_locking_list:
          OF_SYM table_alias_ref_list
        ;

opt_locked_row_action:
          %empty
        | locked_row_action
        ;

locked_row_action:
          SKIP_SYM LOCKED_SYM
        | NOWAIT_SYM
        ;

select_item_list:
          select_item_list ',' select_item
        | select_item
        | '*'
        ;

select_item:
          table_wild
        | expr select_alias
        ;

select_alias:
          %empty
        | AS ident
        | AS TEXT_STRING_validated
        | ident
        | TEXT_STRING_validated
        ;

optional_braces:
          %empty
        | '(' ')'
        ;

expr:
          expr or expr %prec OR_SYM
        | expr XOR expr %prec XOR
        | expr and expr %prec AND_SYM
        | NOT_SYM expr %prec NOT_SYM
        | bool_pri IS TRUE_SYM %prec IS
        | bool_pri IS not TRUE_SYM %prec IS
        | bool_pri IS FALSE_SYM %prec IS
        | bool_pri IS not FALSE_SYM %prec IS
        | bool_pri IS UNKNOWN_SYM %prec IS
        | bool_pri IS not UNKNOWN_SYM %prec IS
        | bool_pri %prec SET_VAR
        ;

bool_pri:
          bool_pri IS NULL_SYM %prec IS
        | bool_pri IS not NULL_SYM %prec IS
        | bool_pri comp_op predicate
        | bool_pri comp_op all_or_any table_subquery %prec EQ
        | predicate %prec SET_VAR
        ;

predicate:
          bit_expr IN_SYM table_subquery
        | bit_expr not IN_SYM table_subquery
        | bit_expr IN_SYM '(' expr ')'
        | bit_expr IN_SYM '(' expr ',' expr_list ')'
        | bit_expr not IN_SYM '(' expr ')'
        | bit_expr not IN_SYM '(' expr ',' expr_list ')'
        | bit_expr MEMBER_SYM opt_of '(' simple_expr ')'
        | bit_expr BETWEEN_SYM bit_expr AND_SYM predicate
        | bit_expr not BETWEEN_SYM bit_expr AND_SYM predicate
        | bit_expr SOUNDS_SYM LIKE bit_expr
        | bit_expr LIKE simple_expr
        | bit_expr LIKE simple_expr ESCAPE_SYM simple_expr %prec LIKE
        | bit_expr not LIKE simple_expr
        | bit_expr not LIKE simple_expr ESCAPE_SYM simple_expr %prec LIKE
        | bit_expr REGEXP bit_expr
        | bit_expr not REGEXP bit_expr
        | bit_expr %prec SET_VAR
        ;

opt_of:
          OF_SYM
        | %empty
        ;

bit_expr:
          bit_expr '|' bit_expr %prec '|'
        | bit_expr '&' bit_expr %prec '&'
        | bit_expr SHIFT_LEFT bit_expr %prec SHIFT_LEFT
        | bit_expr SHIFT_RIGHT bit_expr %prec SHIFT_RIGHT
        | bit_expr '+' bit_expr %prec '+'
        | bit_expr '-' bit_expr %prec '-'
        | bit_expr '+' INTERVAL_SYM expr interval %prec '+'
        | bit_expr '-' INTERVAL_SYM expr interval %prec '-'
        | bit_expr '*' bit_expr %prec '*'
        | bit_expr '/' bit_expr %prec '/'
        | bit_expr '%' bit_expr %prec '%'
        | bit_expr DIV_SYM bit_expr %prec DIV_SYM
        | bit_expr MOD_SYM bit_expr %prec MOD_SYM
        | bit_expr '^' bit_expr
        | simple_expr %prec SET_VAR
        ;

or:
          OR_SYM
        | OR2_SYM
        ;

and:
          AND_SYM
        | AND_AND_SYM
        ;

not:
          NOT_SYM
        | NOT2_SYM
        ;

not2:
          '!'
        | NOT2_SYM
        ;

comp_op:
          EQ
        | EQUAL_SYM
        | GE
        | GT_SYM
        | LE
        | LT
        | NE
        ;

all_or_any:
          ALL
        | ANY_SYM
        ;

simple_expr:
          simple_ident
        | function_call_keyword
        | function_call_nonkeyword
        | function_call_generic
        | function_call_conflict
        | simple_expr COLLATE_SYM ident_or_text %prec NEG
        | literal_or_null
        | param_marker
        | rvalue_system_or_user_variable
        | in_expression_user_variable_assignment
        | set_function_specification
        | window_func_call
        | simple_expr OR_OR_SYM simple_expr
        | '+' simple_expr %prec NEG
        | '-' simple_expr %prec NEG
        | '~' simple_expr %prec NEG
        | not2 simple_expr %prec NEG
        | row_subquery
        | '(' expr ')'
        | '(' expr ',' expr_list ')'
        | ROW_SYM '(' expr ',' expr_list ')'
        | EXISTS table_subquery
        | '{' ident expr '}'
        | MATCH ident_list_arg AGAINST '(' bit_expr fulltext_options ')'
        | BINARY_SYM simple_expr %prec NEG
        | CAST_SYM '(' expr AS cast_type opt_array_cast ')'
        | CAST_SYM '(' expr AT_SYM LOCAL_SYM AS cast_type opt_array_cast ')'
        | CAST_SYM '(' expr AT_SYM TIME_SYM ZONE_SYM opt_interval TEXT_STRING_literal AS DATETIME_SYM type_datetime_precision ')'
        | CASE_SYM opt_expr when_list opt_else END
        | CONVERT_SYM '(' expr ',' cast_type ')'
        | CONVERT_SYM '(' expr USING charset_name ')'
        | DEFAULT_SYM '(' simple_ident ')'
        | VALUES '(' simple_ident_nospvar ')'
        | INTERVAL_SYM expr interval '+' expr %prec INTERVAL_SYM
        | simple_ident JSON_SEPARATOR_SYM TEXT_STRING_literal
        | simple_ident JSON_UNQUOTED_SEPARATOR_SYM TEXT_STRING_literal
        ;

opt_array_cast:
          %empty
        | ARRAY_SYM
        ;

function_call_keyword:
          CHAR_SYM '(' expr_list ')'
        | CHAR_SYM '(' expr_list USING charset_name ')'
        | CURRENT_USER optional_braces
        | DATE_SYM '(' expr ')'
        | DAY_SYM '(' expr ')'
        | HOUR_SYM '(' expr ')'
        | INSERT_SYM '(' expr ',' expr ',' expr ',' expr ')'
        | INTERVAL_SYM '(' expr ',' expr ')' %prec INTERVAL_SYM
        | INTERVAL_SYM '(' expr ',' expr ',' expr_list ')' %prec INTERVAL_SYM
        | JSON_DUALITY_OBJECT_SYM '(' opt_jdv_table_tags jdv_name_value_list ')'
        | JSON_VALUE_SYM '(' simple_expr ',' text_literal opt_returning_type opt_on_empty_or_error ')'
        | LEFT '(' expr ',' expr ')'
        | MINUTE_SYM '(' expr ')'
        | MONTH_SYM '(' expr ')'
        | RIGHT '(' expr ',' expr ')'
        | SECOND_SYM '(' expr ')'
        | TIME_SYM '(' expr ')'
        | TIMESTAMP_SYM '(' expr ')'
        | TIMESTAMP_SYM '(' expr ',' expr ')'
        | TRIM '(' expr ')'
        | TRIM '(' LEADING expr FROM expr ')'
        | TRIM '(' TRAILING expr FROM expr ')'
        | TRIM '(' BOTH expr FROM expr ')'
        | TRIM '(' LEADING FROM expr ')'
        | TRIM '(' TRAILING FROM expr ')'
        | TRIM '(' BOTH FROM expr ')'
        | TRIM '(' expr FROM expr ')'
        | USER '(' ')'
        | YEAR_SYM '(' expr ')'
        ;

opt_jdv_table_tags:
          %empty
        | WITH jdv_table_tag
        | WITH '(' jdv_table_tags ')'
        ;

jdv_table_tag:
          INSERT_SYM
        | UPDATE_SYM
        | DELETE_SYM
        | NO_SYM INSERT_SYM
        | NO_SYM UPDATE_SYM
        | NO_SYM DELETE_SYM
        ;

jdv_table_tags:
          jdv_table_tag
        | jdv_table_tags ',' jdv_table_tag
        ;

jdv_name_value_list:
          jdv_name_value
        | jdv_name_value_list ',' jdv_name_value
        ;

jdv_name_value:
          TEXT_STRING_sys ':' expr
        ;

function_call_nonkeyword:
          ADDDATE_SYM '(' expr ',' expr ')'
        | ADDDATE_SYM '(' expr ',' INTERVAL_SYM expr interval ')'
        | CURDATE optional_braces
        | CURTIME func_datetime_precision
        | DATE_ADD_INTERVAL '(' expr ',' INTERVAL_SYM expr interval ')' %prec INTERVAL_SYM
        | DATE_SUB_INTERVAL '(' expr ',' INTERVAL_SYM expr interval ')' %prec INTERVAL_SYM
        | EXTRACT_SYM '(' interval FROM expr ')'
        | GET_FORMAT '(' date_time_type ',' expr ')'
        | LOG_SYM '(' expr ')'
        | LOG_SYM '(' expr ',' expr ')'
        | now
        | POSITION_SYM '(' bit_expr IN_SYM expr ')'
        | SUBDATE_SYM '(' expr ',' expr ')'
        | SUBDATE_SYM '(' expr ',' INTERVAL_SYM expr interval ')'
        | SUBSTRING '(' expr ',' expr ',' expr ')'
        | SUBSTRING '(' expr ',' expr ')'
        | SUBSTRING '(' expr FROM expr FOR_SYM expr ')'
        | SUBSTRING '(' expr FROM expr ')'
        | SYSDATE func_datetime_precision
        | TIMESTAMP_ADD '(' interval_time_stamp ',' expr ',' expr ')'
        | TIMESTAMP_DIFF '(' interval_time_stamp ',' expr ',' expr ')'
        | UTC_DATE_SYM optional_braces
        | UTC_TIME_SYM func_datetime_precision
        | UTC_TIMESTAMP_SYM func_datetime_precision
        ;

opt_returning_type:
          %empty
        | RETURNING_SYM cast_type
        ;

function_call_conflict:
          ASCII_SYM '(' expr ')'
        | CHARSET '(' expr ')'
        | COALESCE '(' expr_list ')'
        | COLLATION_SYM '(' expr ')'
        | DATABASE '(' ')'
        | IF '(' expr ',' expr ',' expr ')'
        | FORMAT_SYM '(' expr ',' expr ')'
        | FORMAT_SYM '(' expr ',' expr ',' expr ')'
        | MICROSECOND_SYM '(' expr ')'
        | MOD_SYM '(' expr ',' expr ')'
        | QUARTER_SYM '(' expr ')'
        | REPEAT_SYM '(' expr ',' expr ')'
        | REPLACE_SYM '(' expr ',' expr ',' expr ')'
        | REVERSE_SYM '(' expr ')'
        | ROW_COUNT_SYM '(' ')'
        | TRUNCATE_SYM '(' expr ',' expr ')'
        | WEEK_SYM '(' expr ')'
        | WEEK_SYM '(' expr ',' expr ')'
        | WEIGHT_STRING_SYM '(' expr ')'
        | WEIGHT_STRING_SYM '(' expr AS CHAR_SYM ws_num_codepoints ')'
        | WEIGHT_STRING_SYM '(' expr AS BINARY_SYM ws_num_codepoints ')'
        | WEIGHT_STRING_SYM '(' expr ',' ulong_num ',' ulong_num ',' ulong_num ')'
        | geometry_function
        ;

geometry_function:
          GEOMETRYCOLLECTION_SYM '(' opt_expr_list ')'
        | LINESTRING_SYM '(' expr_list ')'
        | MULTILINESTRING_SYM '(' expr_list ')'
        | MULTIPOINT_SYM '(' expr_list ')'
        | MULTIPOLYGON_SYM '(' expr_list ')'
        | POINT_SYM '(' expr ',' expr ')'
        | POLYGON_SYM '(' expr_list ')'
        ;

function_call_generic:
          IDENT_sys '(' opt_udf_expr_list ')'
        | ident '.' ident '(' opt_expr_list ')'
        ;

fulltext_options:
          opt_natural_language_mode opt_query_expansion
        | IN_SYM BOOLEAN_SYM MODE_SYM
        ;

opt_natural_language_mode:
          %empty
        | IN_SYM NATURAL LANGUAGE_SYM MODE_SYM
        ;

opt_query_expansion:
          %empty
        | WITH QUERY_SYM EXPANSION_SYM
        ;

opt_udf_expr_list:
          %empty
        | udf_expr_list
        ;

udf_expr_list:
          udf_expr
        | udf_expr_list ',' udf_expr
        ;

udf_expr:
          expr select_alias
        ;

set_function_specification:
          sum_expr
        | grouping_operation
        ;

sum_expr:
          AVG_SYM '(' in_sum_expr ')' opt_windowing_clause
        | AVG_SYM '(' DISTINCT in_sum_expr ')' opt_windowing_clause
        | BIT_AND_SYM '(' in_sum_expr ')' opt_windowing_clause
        | BIT_OR_SYM '(' in_sum_expr ')' opt_windowing_clause
        | JSON_ARRAYAGG '(' in_sum_expr opt_json_constructor_null_clause ')' opt_windowing_clause
        | JSON_OBJECTAGG '(' in_sum_expr ',' in_sum_expr ')' opt_windowing_clause
        | ST_COLLECT_SYM '(' in_sum_expr ')' opt_windowing_clause
        | ST_COLLECT_SYM '(' DISTINCT in_sum_expr ')' opt_windowing_clause
        | BIT_XOR_SYM '(' in_sum_expr ')' opt_windowing_clause
        | COUNT_SYM '(' opt_all '*' ')' opt_windowing_clause
        | COUNT_SYM '(' in_sum_expr ')' opt_windowing_clause
        | COUNT_SYM '(' DISTINCT expr_list ')' opt_windowing_clause
        | MIN_SYM '(' in_sum_expr ')' opt_windowing_clause
        | MIN_SYM '(' DISTINCT in_sum_expr ')' opt_windowing_clause
        | MAX_SYM '(' in_sum_expr ')' opt_windowing_clause
        | MAX_SYM '(' DISTINCT in_sum_expr ')' opt_windowing_clause
        | STD_SYM '(' in_sum_expr ')' opt_windowing_clause
        | VARIANCE_SYM '(' in_sum_expr ')' opt_windowing_clause
        | STDDEV_SAMP_SYM '(' in_sum_expr ')' opt_windowing_clause
        | VAR_SAMP_SYM '(' in_sum_expr ')' opt_windowing_clause
        | SUM_SYM '(' in_sum_expr ')' opt_windowing_clause
        | SUM_SYM '(' DISTINCT in_sum_expr ')' opt_windowing_clause
        | GROUP_CONCAT_SYM '(' opt_distinct expr_list opt_gorder_clause opt_gconcat_separator ')' opt_windowing_clause
        ;

sampling_method:
          SYSTEM_SYM
        | BERNOULLI_SYM
        ;

sampling_percentage:
          NUM_literal
        | '@' ident_or_text
        | param_marker
        ;

opt_tablesample_clause:
          %empty
        | TABLESAMPLE_SYM sampling_method '(' sampling_percentage ')'
        ;

window_func_call:
          ROW_NUMBER_SYM '(' ')' windowing_clause
        | RANK_SYM '(' ')' windowing_clause
        | DENSE_RANK_SYM '(' ')' windowing_clause
        | CUME_DIST_SYM '(' ')' windowing_clause
        | PERCENT_RANK_SYM '(' ')' windowing_clause
        | NTILE_SYM '(' stable_integer ')' windowing_clause
        | LEAD_SYM '(' expr opt_lead_lag_info ')' opt_null_treatment windowing_clause
        | LAG_SYM '(' expr opt_lead_lag_info ')' opt_null_treatment windowing_clause
        | FIRST_VALUE_SYM '(' expr ')' opt_null_treatment windowing_clause
        | LAST_VALUE_SYM '(' expr ')' opt_null_treatment windowing_clause
        | NTH_VALUE_SYM '(' expr ',' simple_expr ')' opt_from_first_last opt_null_treatment windowing_clause
        ;

opt_lead_lag_info:
          %empty
        | ',' stable_integer opt_ll_default
        ;

stable_integer:
          int64_literal
        | param_or_var
        ;

param_or_var:
          param_marker
        | ident
        | '@' ident_or_text
        ;

opt_ll_default:
          %empty
        | ',' expr
        ;

opt_null_treatment:
          %empty
        | RESPECT_SYM NULLS_SYM
        | IGNORE_SYM NULLS_SYM
        ;

opt_from_first_last:
          %empty
        | FROM FIRST_SYM
        | FROM LAST_SYM
        ;

opt_json_constructor_null_clause:
          %empty
        | NULL_SYM ON_SYM NULL_SYM
        | ABSENT_SYM ON_SYM NULL_SYM
        ;

opt_windowing_clause:
          %empty
        | windowing_clause
        ;

windowing_clause:
          OVER_SYM window_name_or_spec
        ;

window_name_or_spec:
          window_name
        | window_spec
        ;

window_name:
          ident
        ;

window_spec:
          '(' window_spec_details ')'
        ;

window_spec_details:
          opt_existing_window_name opt_partition_clause opt_window_order_by_clause opt_window_frame_clause
        ;

opt_existing_window_name:
          %empty
        | window_name
        ;

opt_partition_clause:
          %empty
        | PARTITION_SYM BY group_list
        ;

opt_window_order_by_clause:
          %empty
        | ORDER_SYM BY order_list
        ;

opt_window_frame_clause:
          %empty
        | window_frame_units window_frame_extent opt_window_frame_exclusion
        ;

window_frame_extent:
          window_frame_start
        | window_frame_between
        ;

window_frame_start:
          UNBOUNDED_SYM PRECEDING_SYM
        | NUM_literal PRECEDING_SYM
        | param_marker PRECEDING_SYM
        | INTERVAL_SYM expr interval PRECEDING_SYM
        | CURRENT_SYM ROW_SYM
        ;

window_frame_between:
          BETWEEN_SYM window_frame_bound AND_SYM window_frame_bound
        ;

window_frame_bound:
          window_frame_start
        | UNBOUNDED_SYM FOLLOWING_SYM
        | NUM_literal FOLLOWING_SYM
        | param_marker FOLLOWING_SYM
        | INTERVAL_SYM expr interval FOLLOWING_SYM
        ;

opt_window_frame_exclusion:
          %empty
        | EXCLUDE_SYM CURRENT_SYM ROW_SYM
        | EXCLUDE_SYM GROUP_SYM
        | EXCLUDE_SYM TIES_SYM
        | EXCLUDE_SYM NO_SYM OTHERS_SYM
        ;

window_frame_units:
          ROWS_SYM
        | RANGE_SYM
        | GROUPS_SYM
        ;

grouping_operation:
          GROUPING_SYM '(' expr_list ')'
        ;

in_expression_user_variable_assignment:
          '@' ident_or_text SET_VAR expr
        ;

rvalue_system_or_user_variable:
          '@' ident_or_text
        | '@' '@' opt_rvalue_system_variable_type rvalue_system_variable
        ;

opt_distinct:
          %empty
        | DISTINCT
        ;

opt_gconcat_separator:
          %empty
        | SEPARATOR_SYM text_string
        ;

opt_gorder_clause:
          %empty
        | ORDER_SYM BY gorder_list
        ;

gorder_list:
          gorder_list ',' order_expr
        | order_expr
        ;

in_sum_expr:
          opt_all expr
        ;

cast_type:
          BINARY_SYM opt_field_length
        | CHAR_SYM opt_field_length opt_charset_with_opt_binary
        | nchar opt_field_length
        | SIGNED_SYM
        | SIGNED_SYM INT_SYM
        | UNSIGNED_SYM
        | UNSIGNED_SYM INT_SYM
        | DATE_SYM
        | YEAR_SYM
        | TIME_SYM type_datetime_precision
        | DATETIME_SYM type_datetime_precision
        | DECIMAL_SYM float_options
        | JSON_SYM
        | real_type
        | FLOAT_SYM standard_float_options
        | POINT_SYM
        | LINESTRING_SYM
        | POLYGON_SYM
        | MULTIPOINT_SYM
        | MULTILINESTRING_SYM
        | MULTIPOLYGON_SYM
        | GEOMETRYCOLLECTION_SYM
        ;

opt_expr_list:
          %empty
        | expr_list
        ;

expr_list:
          expr
        | expr_list ',' expr
        ;

ident_list_arg:
          ident_list
        | '(' ident_list ')'
        ;

ident_list:
          simple_ident
        | ident_list ',' simple_ident
        ;

opt_expr:
          %empty
        | expr
        ;

opt_else:
          %empty
        | ELSE expr
        ;

when_list:
          WHEN_SYM expr THEN_SYM expr
        | when_list WHEN_SYM expr THEN_SYM expr
        ;

table_reference:
          table_factor
        | joined_table
        | '{' OJ_SYM esc_table_reference '}'
        ;

esc_table_reference:
          table_factor
        | joined_table
        ;

joined_table:
          table_reference inner_join_type table_reference ON_SYM expr
        | table_reference inner_join_type table_reference USING '(' using_list ')'
        | table_reference outer_join_type table_reference ON_SYM expr
        | table_reference outer_join_type table_reference USING '(' using_list ')'
        | table_reference inner_join_type table_reference %prec CONDITIONLESS_JOIN
        | table_reference natural_join_type table_factor
        ;

natural_join_type:
          NATURAL opt_inner JOIN_SYM
        | NATURAL RIGHT opt_outer JOIN_SYM
        | NATURAL LEFT opt_outer JOIN_SYM
        ;

inner_join_type:
          JOIN_SYM
        | INNER_SYM JOIN_SYM
        | CROSS JOIN_SYM
        | STRAIGHT_JOIN
        ;

outer_join_type:
          LEFT opt_outer JOIN_SYM
        | RIGHT opt_outer JOIN_SYM
        ;

opt_inner:
          %empty
        | INNER_SYM
        ;

opt_outer:
          %empty
        | OUTER_SYM
        ;

opt_use_partition:
          %empty
        | use_partition
        ;

use_partition:
          PARTITION_SYM '(' using_list ')'
        ;

table_factor:
          single_table
        | single_table_parens
        | derived_table
        | joined_table_parens
        | table_reference_list_parens
        | table_function
        ;

table_reference_list_parens:
          '(' table_reference_list_parens ')'
        | '(' table_reference_list ',' table_reference ')'
        ;

single_table_parens:
          '(' single_table_parens ')'
        | '(' single_table ')'
        ;

single_table:
          table_ident opt_use_partition opt_table_alias opt_key_definition opt_tablesample_clause
        ;

joined_table_parens:
          '(' joined_table_parens ')'
        | '(' joined_table ')'
        ;

derived_table:
          table_subquery opt_table_alias opt_derived_column_list
        | LATERAL_SYM table_subquery opt_table_alias opt_derived_column_list
        ;

table_function:
          JSON_TABLE_SYM '(' expr ',' text_literal columns_clause ')' opt_table_alias
        ;

columns_clause:
          COLUMNS '(' columns_list ')'
        ;

columns_list:
          jt_column
        | columns_list ',' jt_column
        ;

jt_column:
          ident FOR_SYM ORDINALITY_SYM
        | ident type opt_collate jt_column_type PATH_SYM text_literal opt_on_empty_or_error_json_table
        | NESTED_SYM PATH_SYM text_literal columns_clause
        ;

jt_column_type:
          %empty
        | EXISTS
        ;

opt_on_empty_or_error:
          %empty
        | on_empty
        | on_error
        | on_empty on_error
        ;

opt_on_empty_or_error_json_table:
          opt_on_empty_or_error
        | on_error on_empty
        ;

on_empty:
          json_on_response ON_SYM EMPTY_SYM
        ;

on_error:
          json_on_response ON_SYM ERROR_SYM
        ;

json_on_response:
          ERROR_SYM
        | NULL_SYM
        | DEFAULT_SYM signed_literal
        ;

index_hint_clause:
          %empty
        | FOR_SYM JOIN_SYM
        | FOR_SYM ORDER_SYM BY
        | FOR_SYM GROUP_SYM BY
        ;

index_hint_type:
          FORCE_SYM
        | IGNORE_SYM
        ;

index_hint_definition:
          index_hint_type key_or_index index_hint_clause '(' key_usage_list ')'
        | USE_SYM key_or_index index_hint_clause '(' opt_key_usage_list ')'
        ;

index_hints_list:
          index_hint_definition
        | index_hints_list index_hint_definition
        ;

opt_index_hints_list:
          %empty
        | index_hints_list
        ;

opt_key_definition:
          opt_index_hints_list
        ;

opt_key_usage_list:
          %empty
        | key_usage_list
        ;

key_usage_element:
          ident
        | PRIMARY_SYM
        ;

key_usage_list:
          key_usage_element
        | key_usage_list ',' key_usage_element
        ;

using_list:
          ident_string_list
        ;

ident_string_list:
          ident
        | ident_string_list ',' ident
        ;

interval:
          interval_time_stamp
        | DAY_HOUR_SYM
        | DAY_MICROSECOND_SYM
        | DAY_MINUTE_SYM
        | DAY_SECOND_SYM
        | HOUR_MICROSECOND_SYM
        | HOUR_MINUTE_SYM
        | HOUR_SECOND_SYM
        | MINUTE_MICROSECOND_SYM
        | MINUTE_SECOND_SYM
        | SECOND_MICROSECOND_SYM
        | YEAR_MONTH_SYM
        ;

interval_time_stamp:
          DAY_SYM
        | WEEK_SYM
        | HOUR_SYM
        | MINUTE_SYM
        | MONTH_SYM
        | QUARTER_SYM
        | SECOND_SYM
        | MICROSECOND_SYM
        | YEAR_SYM
        ;

date_time_type:
          DATE_SYM
        | TIME_SYM
        | TIMESTAMP_SYM
        | DATETIME_SYM
        ;

opt_as:
          %empty
        | AS
        ;

opt_table_alias:
          %empty
        | opt_as ident
        ;

opt_all:
          %empty
        | ALL
        ;

opt_where_clause:
          %empty
        | where_clause
        ;

where_clause:
          WHERE expr
        ;

opt_having_clause:
          %empty
        | HAVING expr
        ;

opt_qualify_clause:
          %empty
        | QUALIFY_SYM expr
        ;

with_clause:
          WITH with_list
        | WITH RECURSIVE_SYM with_list
        ;

with_list:
          with_list ',' common_table_expr
        | common_table_expr
        ;

common_table_expr:
          ident opt_derived_column_list AS table_subquery
        ;

opt_derived_column_list:
          %empty
        | '(' simple_ident_list ')'
        ;

simple_ident_list:
          ident
        | simple_ident_list ',' ident
        ;

opt_window_clause:
          %empty
        | WINDOW_SYM window_definition_list
        ;

window_definition_list:
          window_definition
        | window_definition_list ',' window_definition
        ;

window_definition:
          window_name AS window_spec
        ;

opt_group_clause:
          %empty
        | GROUP_SYM BY simple_grouping_expr_list olap_opt
        | GROUP_SYM BY ROLLUP_SYM '(' simple_grouping_expr_list ')'
        | GROUP_SYM BY CUBE_SYM '(' simple_grouping_expr_list ')'
        | GROUP_SYM BY GROUPING_SYM SETS_SYM '(' grouping_set_list ')'
        ;

group_list:
          group_list ',' grouping_expr
        | grouping_expr
        ;

simple_grouping_expr_list:
          group_list
        ;

empty_grouping_set:
          '(' ')'
        ;

grouping_set_list:
          grouping_set_list ',' '(' group_list ')'
        | grouping_set_list ',' empty_grouping_set
        | '(' simple_grouping_expr_list ')'
        | empty_grouping_set
        ;

olap_opt:
          %empty
        | WITH_ROLLUP_SYM
        ;

alter_order_list:
          alter_order_list ',' alter_order_item
        | alter_order_item
        ;

alter_order_item:
          simple_ident_nospvar opt_ordering_direction
        ;

opt_order_clause:
          %empty
        | order_clause
        ;

order_clause:
          ORDER_SYM BY order_list
        ;

order_list:
          order_list ',' order_expr
        | order_expr
        ;

opt_ordering_direction:
          %empty
        | ordering_direction
        ;

ordering_direction:
          ASC
        | DESC
        ;

opt_limit_clause:
          %empty
        | limit_clause
        ;

limit_clause:
          LIMIT limit_options
        ;

limit_options:
          limit_option
        | limit_option ',' limit_option
        | limit_option OFFSET_SYM limit_option
        ;

limit_option:
          ident
        | param_marker
        | ULONGLONG_NUM
        | LONG_NUM
        | NUM
        ;

opt_simple_limit:
          %empty
        | LIMIT limit_option
        ;

ulong_num:
          NUM
        | HEX_NUM
        | LONG_NUM
        | ULONGLONG_NUM
        | DECIMAL_NUM
        | FLOAT_NUM
        ;

real_ulong_num:
          NUM
        | HEX_NUM
        | LONG_NUM
        | ULONGLONG_NUM
        | dec_num_error
        ;

ulonglong_num:
          NUM
        | ULONGLONG_NUM
        | LONG_NUM
        | DECIMAL_NUM
        | FLOAT_NUM
        ;

real_ulonglong_num:
          NUM
        | HEX_NUM
        | ULONGLONG_NUM
        | LONG_NUM
        | dec_num_error
        ;

dec_num_error:
          dec_num
        ;

dec_num:
          DECIMAL_NUM
        | FLOAT_NUM
        ;

select_var_list:
          select_var_list ',' select_var_ident
        | select_var_ident
        ;

select_var_ident:
          '@' ident_or_text
        | ident_or_text
        ;

into_clause:
          INTO into_destination
        ;

outfile_uri:
          URL_SYM text_string
        | URI_SYM text_string
        ;

opt_outfile_file_info:
          %empty
        | outfile_file_info_list
        ;

outfile_file_info_list:
          outfile_file_info_list outfile_file_info_elem
        | outfile_file_info_elem
        ;

outfile_file_info_elem:
          FORMAT_SYM ident_or_text
        | COMPRESSION_SYM ident_or_text
        | HEADER_SYM ON_SYM
        | HEADER_SYM OFF_SYM
        | character_set charset_name
        ;

into_destination:
          OUTFILE outfile_uri opt_outfile_file_info opt_field_term opt_line_term
        | OUTFILE WITH PARAMETERS_SYM json_attribute
        | OUTFILE TEXT_STRING_filesystem opt_outfile_file_info opt_field_term opt_line_term
        | DUMPFILE TEXT_STRING_filesystem
        | select_var_list
        ;

do_stmt:
          DO_SYM select_item_list
        ;

drop_table_stmt:
          DROP opt_temporary table_or_tables if_exists table_list opt_restrict
        ;

drop_index_stmt:
          DROP INDEX_SYM ident ON_SYM table_ident opt_index_lock_and_algorithm
        ;

drop_database_stmt:
          DROP DATABASE if_exists ident
        ;

drop_function_stmt:
          DROP FUNCTION_SYM if_exists ident '.' ident
        | DROP FUNCTION_SYM if_exists ident
        ;

drop_resource_group_stmt:
          DROP RESOURCE_SYM GROUP_SYM ident opt_force
        ;

drop_procedure_stmt:
          DROP PROCEDURE_SYM if_exists sp_name
        ;

drop_user_stmt:
          DROP USER if_exists user_list
        ;

drop_view_stmt:
          DROP VIEW_SYM if_exists table_list opt_restrict
        ;

drop_event_stmt:
          DROP EVENT_SYM if_exists sp_name
        ;

drop_trigger_stmt:
          DROP TRIGGER_SYM if_exists sp_name
        ;

drop_tablespace_stmt:
          DROP TABLESPACE_SYM ident opt_drop_ts_options
        ;

drop_undo_tablespace_stmt:
          DROP UNDO_SYM TABLESPACE_SYM ident opt_undo_tablespace_options
        ;

drop_logfile_stmt:
          DROP LOGFILE_SYM GROUP_SYM ident opt_drop_ts_options
        ;

drop_server_stmt:
          DROP SERVER_SYM if_exists ident_or_text
        ;

drop_srs_stmt:
          DROP SPATIAL_SYM REFERENCE_SYM SYSTEM_SYM if_exists real_ulonglong_num
        ;

drop_role_stmt:
          DROP ROLE_SYM if_exists role_list
        ;

drop_masking_policy_stmt:
          DROP MASKING_SYM POLICY_SYM if_exists ident
        ;

table_list:
          table_ident
        | table_list ',' table_ident
        ;

table_alias_ref_list:
          table_ident_opt_wild
        | table_alias_ref_list ',' table_ident_opt_wild
        ;

if_exists:
          %empty
        | IF EXISTS
        ;

opt_ignore_unknown_user:
          %empty
        | IGNORE_SYM UNKNOWN_SYM USER
        ;

opt_temporary:
          %empty
        | TEMPORARY
        ;

opt_temporary_or_external:
          %empty
        | TEMPORARY
        | EXTERNAL_SYM
        ;

opt_drop_ts_options:
          %empty
        | drop_ts_option_list
        ;

drop_ts_option_list:
          drop_ts_option
        | drop_ts_option_list opt_comma drop_ts_option
        ;

drop_ts_option:
          ts_option_engine
        | ts_option_wait
        ;

insert_stmt:
          INSERT_SYM insert_lock_option opt_ignore opt_INTO table_ident opt_use_partition insert_from_constructor opt_values_reference opt_insert_update_list
        | INSERT_SYM insert_lock_option opt_ignore opt_INTO table_ident opt_use_partition SET_SYM update_list opt_values_reference opt_insert_update_list
        | INSERT_SYM insert_lock_option opt_ignore opt_INTO table_ident opt_use_partition insert_query_expression opt_insert_update_list
        ;

replace_stmt:
          REPLACE_SYM replace_lock_option opt_INTO table_ident opt_use_partition insert_from_constructor
        | REPLACE_SYM replace_lock_option opt_INTO table_ident opt_use_partition SET_SYM update_list
        | REPLACE_SYM replace_lock_option opt_INTO table_ident opt_use_partition insert_query_expression
        ;

insert_lock_option:
          %empty
        | LOW_PRIORITY
        | DELAYED_SYM
        | HIGH_PRIORITY
        ;

replace_lock_option:
          opt_low_priority
        | DELAYED_SYM
        ;

opt_INTO:
          %empty
        | INTO
        ;

insert_from_constructor:
          insert_values
        | '(' ')' insert_values
        | '(' insert_columns ')' insert_values
        ;

insert_query_expression:
          query_expression_with_opt_locking_clauses
        | '(' ')' query_expression_with_opt_locking_clauses
        | '(' insert_columns ')' query_expression_with_opt_locking_clauses
        ;

insert_columns:
          insert_columns ',' insert_column
        | insert_column
        ;

insert_values:
          value_or_values values_list
        ;

query_expression_with_opt_locking_clauses:
          query_expression
        | query_expression locking_clause_list
        ;

value_or_values:
          VALUE_SYM
        | VALUES
        ;

values_list:
          values_list ',' row_value
        | row_value
        ;

values_row_list:
          values_row_list ',' row_value_explicit
        | row_value_explicit
        ;

equal:
          EQ
        | SET_VAR
        ;

opt_equal:
          %empty
        | equal
        ;

row_value:
          '(' opt_values ')'
        ;

row_value_explicit:
          ROW_SYM '(' opt_values ')'
        ;

opt_values:
          %empty
        | values
        ;

values:
          values ',' expr_or_default
        | expr_or_default
        ;

expr_or_default:
          expr
        | DEFAULT_SYM
        ;

opt_values_reference:
          %empty
        | AS ident opt_derived_column_list
        ;

opt_insert_update_list:
          %empty
        | ON_SYM DUPLICATE_SYM KEY_SYM UPDATE_SYM update_list
        ;

update_stmt:
          opt_with_clause UPDATE_SYM opt_low_priority opt_ignore table_reference_list SET_SYM update_list opt_where_clause opt_order_clause opt_simple_limit
        ;

opt_with_clause:
          %empty
        | with_clause
        ;

update_list:
          update_list ',' update_elem
        | update_elem
        ;

update_elem:
          simple_ident_nospvar equal expr_or_default
        ;

opt_low_priority:
          %empty
        | LOW_PRIORITY
        ;

delete_stmt:
          opt_with_clause DELETE_SYM opt_delete_options FROM table_ident opt_table_alias opt_use_partition opt_where_clause opt_order_clause opt_simple_limit
        | opt_with_clause DELETE_SYM opt_delete_options table_alias_ref_list FROM table_reference_list opt_where_clause
        | opt_with_clause DELETE_SYM opt_delete_options FROM table_alias_ref_list USING table_reference_list opt_where_clause
        ;

opt_wild:
          %empty
        | '.' '*'
        ;

opt_delete_options:
          %empty
        | opt_delete_option opt_delete_options
        ;

opt_delete_option:
          QUICK
        | LOW_PRIORITY
        | IGNORE_SYM
        ;

truncate_stmt:
          TRUNCATE_SYM opt_table table_ident
        ;

opt_table:
          %empty
        | TABLE_SYM
        ;

opt_profile_defs:
          %empty
        | profile_defs
        ;

profile_defs:
          profile_def
        | profile_defs ',' profile_def
        ;

profile_def:
          CPU_SYM
        | MEMORY_SYM
        | BLOCK_SYM IO_SYM
        | CONTEXT_SYM SWITCHES_SYM
        | PAGE_SYM FAULTS_SYM
        | IPC_SYM
        | SWAPS_SYM
        | SOURCE_SYM
        | ALL
        ;

opt_for_query:
          %empty
        | FOR_SYM QUERY_SYM NUM
        ;

show_databases_stmt:
          SHOW DATABASES opt_wild_or_where
        ;

show_tables_stmt:
          SHOW opt_show_cmd_type TABLES opt_db opt_wild_or_where
        ;

show_triggers_stmt:
          SHOW opt_full TRIGGERS_SYM opt_db opt_wild_or_where
        ;

show_events_stmt:
          SHOW EVENTS_SYM opt_db opt_wild_or_where
        ;

show_table_status_stmt:
          SHOW TABLE_SYM STATUS_SYM opt_db opt_wild_or_where
        ;

show_open_tables_stmt:
          SHOW OPEN_SYM TABLES opt_db opt_wild_or_where
        ;

show_plugins_stmt:
          SHOW PLUGINS_SYM
        ;

show_engine_logs_stmt:
          SHOW ENGINE_SYM engine_or_all LOGS_SYM
        ;

show_engine_mutex_stmt:
          SHOW ENGINE_SYM engine_or_all MUTEX_SYM
        ;

show_engine_status_stmt:
          SHOW ENGINE_SYM engine_or_all STATUS_SYM
        ;

show_columns_stmt:
          SHOW opt_show_cmd_type COLUMNS from_or_in table_ident opt_db opt_wild_or_where
        ;

show_binary_logs_stmt:
          SHOW BINARY_SYM LOGS_SYM
        ;

show_replicas_stmt:
          SHOW REPLICAS_SYM
        ;

show_binlog_events_stmt:
          SHOW BINLOG_SYM EVENTS_SYM opt_binlog_in binlog_from opt_limit_clause
        ;

show_relaylog_events_stmt:
          SHOW RELAYLOG_SYM EVENTS_SYM opt_binlog_in binlog_from opt_limit_clause opt_channel
        ;

show_keys_stmt:
          SHOW opt_extended keys_or_index from_or_in table_ident opt_db opt_where_clause
        ;

show_engines_stmt:
          SHOW opt_storage ENGINES_SYM
        ;

show_count_warnings_stmt:
          SHOW COUNT_SYM '(' '*' ')' WARNINGS
        ;

show_count_errors_stmt:
          SHOW COUNT_SYM '(' '*' ')' ERRORS
        ;

show_warnings_stmt:
          SHOW WARNINGS opt_limit_clause
        ;

show_errors_stmt:
          SHOW ERRORS opt_limit_clause
        ;

show_profiles_stmt:
          SHOW PROFILES_SYM
        ;

show_profile_stmt:
          SHOW PROFILE_SYM opt_profile_defs opt_for_query opt_limit_clause
        ;

show_status_stmt:
          SHOW opt_var_type STATUS_SYM opt_wild_or_where
        ;

show_processlist_stmt:
          SHOW opt_full PROCESSLIST_SYM
        ;

show_variables_stmt:
          SHOW opt_var_type VARIABLES opt_wild_or_where
        ;

show_character_set_stmt:
          SHOW character_set opt_wild_or_where
        ;

show_collation_stmt:
          SHOW COLLATION_SYM opt_wild_or_where
        ;

show_privileges_stmt:
          SHOW PRIVILEGES
        ;

show_grants_stmt:
          SHOW GRANTS
        | SHOW GRANTS FOR_SYM user
        | SHOW GRANTS FOR_SYM user USING user_list
        ;

show_create_database_stmt:
          SHOW CREATE DATABASE opt_if_not_exists ident
        ;

show_create_table_stmt:
          SHOW CREATE TABLE_SYM table_ident
        ;

show_create_view_stmt:
          SHOW CREATE VIEW_SYM table_ident
        ;

show_binary_log_status_stmt:
          SHOW BINARY_SYM LOG_SYM STATUS_SYM
        ;

show_replica_status_stmt:
          SHOW REPLICA_SYM STATUS_SYM opt_channel
        ;

show_create_procedure_stmt:
          SHOW CREATE PROCEDURE_SYM sp_name
        ;

show_create_function_stmt:
          SHOW CREATE FUNCTION_SYM sp_name
        ;

show_create_library_stmt:
          SHOW CREATE LIBRARY_SYM sp_name
        ;

show_library_status_stmt:
          SHOW LIBRARY_SYM STATUS_SYM opt_wild_or_where
        ;

show_create_trigger_stmt:
          SHOW CREATE TRIGGER_SYM sp_name
        ;

show_procedure_status_stmt:
          SHOW PROCEDURE_SYM STATUS_SYM opt_wild_or_where
        ;

show_function_status_stmt:
          SHOW FUNCTION_SYM STATUS_SYM opt_wild_or_where
        ;

show_procedure_code_stmt:
          SHOW PROCEDURE_SYM CODE_SYM sp_name
        ;

show_function_code_stmt:
          SHOW FUNCTION_SYM CODE_SYM sp_name
        ;

show_create_event_stmt:
          SHOW CREATE EVENT_SYM sp_name
        ;

show_create_user_stmt:
          SHOW CREATE USER user
        ;

show_parse_tree_stmt:
          SHOW PARSE_TREE_SYM simple_statement
        ;

show_create_masking_policy_stmt:
          SHOW CREATE MASKING_SYM POLICY_SYM ident
        ;

engine_or_all:
          ident_or_text
        | ALL
        ;

opt_storage:
          %empty
        | STORAGE_SYM
        ;

opt_db:
          %empty
        | from_or_in ident
        ;

opt_full:
          %empty
        | FULL
        ;

opt_extended:
          %empty
        | EXTENDED_SYM
        ;

opt_show_cmd_type:
          %empty
        | FULL
        | EXTENDED_SYM
        | EXTENDED_SYM FULL
        ;

from_or_in:
          FROM
        | IN_SYM
        ;

opt_binlog_in:
          %empty
        | IN_SYM TEXT_STRING_sys
        ;

binlog_from:
          %empty
        | FROM ulonglong_num
        ;

opt_wild_or_where:
          %empty
        | LIKE TEXT_STRING_literal
        | where_clause
        ;

describe_stmt:
          describe_command table_ident opt_describe_column
        ;

explain_stmt:
          describe_command opt_explain_options explainable_stmt
        ;

explainable_stmt:
          opt_explain_for_schema select_stmt
        | opt_explain_for_schema insert_stmt
        | opt_explain_for_schema replace_stmt
        | opt_explain_for_schema update_stmt
        | opt_explain_for_schema delete_stmt
        | FOR_SYM CONNECTION_SYM real_ulong_num
        ;

describe_command:
          DESC
        | DESCRIBE
        ;

opt_explain_format:
          %empty
        | FORMAT_SYM EQ ident_or_text
        ;

opt_explain_options:
          ANALYZE_SYM opt_explain_format opt_explain_into
        | opt_explain_format opt_explain_into
        ;

opt_explain_into:
          %empty
        | INTO '@' ident_or_text
        ;

opt_explain_for_schema:
          %empty
        | FOR_SYM DATABASE ident_or_text
        ;

opt_describe_column:
          %empty
        | text_string
        | ident
        ;

flush:
          FLUSH_SYM opt_no_write_to_binlog {} flush_options
        ;

flush_options:
          table_or_tables opt_table_list {} opt_flush_lock
        | flush_options_list
        ;

opt_flush_lock:
          %empty
        | WITH READ_SYM LOCK_SYM
        | FOR_SYM {} EXPORT_SYM
        ;

flush_options_list:
          flush_options_list ',' flush_option
        | flush_option
        ;

flush_option:
          ERROR_SYM LOGS_SYM
        | ENGINE_SYM LOGS_SYM
        | GENERAL LOGS_SYM
        | SLOW LOGS_SYM
        | BINARY_SYM LOGS_SYM
        | RELAY LOGS_SYM opt_channel
        | PRIVILEGES
        | LOGS_SYM
        | STATUS_SYM
        | RESOURCES
        | OPTIMIZER_COSTS_SYM
        ;

opt_table_list:
          %empty
        | table_list
        ;

reset:
          RESET_SYM {} reset_options
        | RESET_SYM PERSIST_SYM opt_if_exists_ident
        ;

reset_options:
          reset_options ',' reset_option
        | reset_option
        ;

opt_if_exists_ident:
          %empty
        | if_exists persisted_variable_ident
        ;

persisted_variable_ident:
          ident
        | ident '.' ident
        | DEFAULT_SYM '.' ident
        ;

reset_option:
          REPLICA_SYM {} opt_replica_reset_options opt_channel
        | BINARY_SYM LOGS_SYM AND_SYM GTIDS_SYM {} source_reset_options
        ;

opt_replica_reset_options:
          %empty
        | ALL
        ;

source_reset_options:
          %empty
        | TO_SYM real_ulonglong_num
        ;

purge:
          PURGE {} purge_options
        ;

purge_options:
          BINARY_SYM LOGS_SYM purge_option
        ;

purge_option:
          TO_SYM TEXT_STRING_sys
        | BEFORE_SYM expr
        ;

kill:
          KILL_SYM kill_option expr
        ;

kill_option:
          %empty
        | CONNECTION_SYM
        | QUERY_SYM
        ;

use:
          USE_SYM ident
        ;

load_stmt:
          LOAD data_or_xml load_data_lock opt_from_keyword opt_local load_source_type TEXT_STRING_filesystem opt_source_count opt_source_order opt_duplicate INTO TABLE_SYM table_ident opt_use_partition opt_load_data_charset opt_compression_algorithm opt_xml_rows_identified_by opt_field_term opt_line_term opt_ignore_lines opt_field_or_var_spec opt_load_data_set_spec opt_load_parallel opt_load_memory opt_load_algorithm
        ;

data_or_xml:
          DATA_SYM
        | XML_SYM
        ;

opt_local:
          %empty
        | LOCAL_SYM
        ;

opt_from_keyword:
          %empty
        | FROM
        ;

load_data_lock:
          %empty
        | CONCURRENT
        | LOW_PRIORITY
        ;

load_source_type:
          INFILE_SYM
        | URL_SYM
        | URI_SYM
        | S3_SYM
        ;

opt_source_count:
          %empty
        | IDENT_sys NUM
        ;

opt_source_order:
          %empty
        | IN_SYM PRIMARY_SYM KEY_SYM ORDER_SYM
        ;

opt_duplicate:
          %empty
        | duplicate
        ;

duplicate:
          REPLACE_SYM
        | IGNORE_SYM
        ;

opt_field_term:
          %empty
        | COLUMNS field_term_list
        ;

field_term_list:
          field_term_list field_term
        | field_term
        ;

field_term:
          TERMINATED BY text_string
        | OPTIONALLY ENCLOSED BY text_string
        | ENCLOSED BY text_string
        | NOT_SYM ENCLOSED
        | ESCAPED BY text_string
        | DATE_SYM FORMAT_SYM text_string
        | TIME_SYM FORMAT_SYM text_string
        | DATETIME_SYM FORMAT_SYM text_string
        | NULL_SYM AS text_string
        | EMPTY_SYM VALUE_SYM text_string
        ;

opt_line_term:
          %empty
        | LINES line_term_list
        ;

line_term_list:
          line_term_list line_term
        | line_term
        ;

line_term:
          TERMINATED BY text_string
        | STARTING BY text_string
        ;

opt_xml_rows_identified_by:
          %empty
        | ROWS_SYM IDENTIFIED_SYM BY text_string
        ;

opt_ignore_lines:
          %empty
        | IGNORE_SYM NUM lines_or_rows
        ;

lines_or_rows:
          LINES
        | ROWS_SYM
        ;

opt_field_or_var_spec:
          %empty
        | '(' fields_or_vars ')'
        | '(' ')'
        ;

fields_or_vars:
          fields_or_vars ',' field_or_var
        | field_or_var
        ;

field_or_var:
          simple_ident_nospvar
        | '@' ident_or_text
        ;

opt_load_data_set_spec:
          %empty
        | SET_SYM load_data_set_list
        ;

load_data_set_list:
          load_data_set_list ',' load_data_set_elem
        | load_data_set_elem
        ;

load_data_set_elem:
          simple_ident_nospvar equal expr_or_default
        ;

opt_load_algorithm:
          %empty
        | ALGORITHM_SYM EQ BULK_SYM
        ;

opt_compression_algorithm:
          %empty
        | COMPRESSION_SYM EQ TEXT_STRING_sys
        ;

opt_load_parallel:
          %empty
        | PARALLEL_SYM EQ NUM
        ;

opt_load_memory:
          %empty
        | MEMORY_SYM EQ size_number
        ;

text_literal:
          TEXT_STRING
        | NCHAR_STRING
        | UNDERSCORE_CHARSET TEXT_STRING
        | text_literal TEXT_STRING_literal
        ;

text_string:
          TEXT_STRING_literal
        | HEX_NUM
        | BIN_NUM
        ;

param_marker:
          PARAM_MARKER
        ;

signed_literal:
          literal
        | '+' NUM_literal
        | '-' NUM_literal
        ;

signed_literal_or_null:
          signed_literal
        | null_as_literal
        ;

null_as_literal:
          NULL_SYM
        ;

literal:
          text_literal
        | NUM_literal
        | temporal_literal
        | FALSE_SYM
        | TRUE_SYM
        | HEX_NUM
        | BIN_NUM
        | UNDERSCORE_CHARSET HEX_NUM
        | UNDERSCORE_CHARSET BIN_NUM
        ;

literal_or_null:
          literal
        | null_as_literal
        ;

NUM_literal:
          int64_literal
        | DECIMAL_NUM
        | FLOAT_NUM
        ;

int64_literal:
          NUM
        | LONG_NUM
        | ULONGLONG_NUM
        ;

temporal_literal:
          DATE_SYM TEXT_STRING
        | TIME_SYM TEXT_STRING
        | TIMESTAMP_SYM TEXT_STRING
        ;

opt_interval:
          %empty
        | INTERVAL_SYM
        ;

insert_column:
          simple_ident_nospvar
        ;

table_wild:
          ident '.' '*'
        | ident '.' ident '.' '*'
        ;

order_expr:
          expr opt_ordering_direction
        ;

grouping_expr:
          expr
        ;

simple_ident:
          ident
        | simple_ident_q
        ;

simple_ident_nospvar:
          ident
        | simple_ident_q
        ;

simple_ident_q:
          ident '.' ident
        | ident '.' ident '.' ident
        ;

table_ident:
          ident
        | ident '.' ident
        ;

table_ident_opt_wild:
          ident opt_wild
        | ident '.' ident opt_wild
        ;

IDENT_sys:
          IDENT
        | IDENT_QUOTED
        ;

TEXT_STRING_sys_nonewline:
          TEXT_STRING_sys
        ;

filter_wild_db_table_string:
          TEXT_STRING_sys_nonewline
        ;

TEXT_STRING_sys:
          TEXT_STRING
        ;

TEXT_STRING_literal:
          TEXT_STRING
        ;

TEXT_STRING_filesystem:
          TEXT_STRING
        ;

TEXT_STRING_password:
          TEXT_STRING
        ;

TEXT_STRING_hash:
          TEXT_STRING_sys
        | HEX_NUM
        ;

TEXT_STRING_validated:
          TEXT_STRING
        ;

ident:
          IDENT_sys
        | ident_keyword
        ;

role_ident:
          IDENT_sys
        | role_keyword
        ;

label_ident:
          IDENT_sys
        | label_keyword
        ;

lvalue_ident:
          IDENT_sys
        | lvalue_keyword
        ;

ident_or_text:
          ident
        | TEXT_STRING_sys
        | LEX_HOSTNAME
        ;

role_ident_or_text:
          role_ident
        | TEXT_STRING_sys
        | LEX_HOSTNAME
        ;

user_ident_or_text:
          ident_or_text
        | ident_or_text '@' ident_or_text
        ;

user:
          user_ident_or_text
        | CURRENT_USER optional_braces
        ;

role:
          role_ident_or_text
        | role_ident_or_text '@' ident_or_text
        ;

schema:
          ident
        ;

ident_keyword:
          ident_keywords_unambiguous
        | ident_keywords_ambiguous_1_roles_and_labels
        | ident_keywords_ambiguous_2_labels
        | ident_keywords_ambiguous_3_roles
        | ident_keywords_ambiguous_4_system_variables
        ;

ident_keywords_ambiguous_1_roles_and_labels:
          EXECUTE_SYM
        | RESTART_SYM
        | SHUTDOWN
        ;

ident_keywords_ambiguous_2_labels:
          ASCII_SYM
        | BEGIN_SYM
        | BINLOG_SYM
        | BYTE_SYM
        | CACHE_SYM
        | CHARSET
        | CHECKSUM_SYM
        | CLONE_SYM
        | COMMENT_SYM
        | COMMIT_SYM
        | CONTAINS_SYM
        | DEALLOCATE_SYM
        | DO_SYM
        | END
        | FLUSH_SYM
        | FOLLOWS_SYM
        | HANDLER_SYM
        | HELP_SYM
        | IMPORT
        | INSTALL_SYM
        | LANGUAGE_SYM
        | NO_SYM
        | PRECEDES_SYM
        | PREPARE_SYM
        | REPAIR
        | RESET_SYM
        | ROLLBACK_SYM
        | SAVEPOINT_SYM
        | SIGNED_SYM
        | SLAVE
        | START_SYM
        | STOP_SYM
        | TRUNCATE_SYM
        | UNICODE_SYM
        | UNINSTALL_SYM
        | XA_SYM
        ;

label_keyword:
          ident_keywords_unambiguous
        | ident_keywords_ambiguous_3_roles
        | ident_keywords_ambiguous_4_system_variables
        ;

ident_keywords_ambiguous_3_roles:
          EVENT_SYM
        | FILE_SYM
        | NONE_SYM
        | PROCESS
        | PROXY_SYM
        | RELOAD
        | REPLICATION
        | RESOURCE_SYM
        | SUPER_SYM
        ;

ident_keywords_unambiguous:
          ABSENT_SYM
        | ACTION
        | ACCOUNT_SYM
        | ACTIVE_SYM
        | ADDDATE_SYM
        | ADMIN_SYM
        | AFTER_SYM
        | AGAINST
        | AGGREGATE_SYM
        | ALGORITHM_SYM
        | ALLOW_MISSING_FILES_SYM
        | ALWAYS_SYM
        | ANY_SYM
        | ARRAY_SYM
        | AT_SYM
        | ATTRIBUTE_SYM
        | AUTHENTICATION_SYM
        | AUTOEXTEND_SIZE_SYM
        | AUTO_SYM
        | AUTO_INC
        | AUTO_REFRESH_SYM
        | AUTO_REFRESH_SOURCE_SYM
        | AVG_ROW_LENGTH
        | AVG_SYM
        | BACKUP_SYM
        | BERNOULLI_SYM
        | BIT_SYM %prec KEYWORD_USED_AS_IDENT
        | BLOCK_SYM
        | BOOLEAN_SYM
        | BOOL_SYM
        | BTREE_SYM
        | BUCKETS_SYM
        | BULK_SYM
        | CASCADED
        | CATALOG_NAME_SYM
        | CHAIN_SYM
        | CHALLENGE_RESPONSE_SYM
        | CHANGED
        | CHANNEL_SYM
        | CIPHER_SYM
        | CLASS_ORIGIN_SYM
        | CLIENT_SYM
        | CLOSE_SYM
        | COALESCE
        | CODE_SYM
        | COLLATION_SYM
        | COLUMNS
        | COLUMN_FORMAT_SYM
        | COLUMN_NAME_SYM
        | COMMITTED_SYM
        | COMPACT_SYM
        | COMPLETION_SYM
        | COMPONENT_SYM
        | COMPRESSED_SYM
        | COMPRESSION_SYM
        | CONCURRENT
        | CONNECTION_SYM
        | CONSISTENT_SYM
        | CONSTRAINT_CATALOG_SYM
        | CONSTRAINT_NAME_SYM
        | CONSTRAINT_SCHEMA_SYM
        | CONTEXT_SYM
        | CPU_SYM
        | CURRENT_SYM
        | CURSOR_NAME_SYM
        | DATAFILE_SYM
        | DATA_SYM
        | DATETIME_SYM
        | DATE_SYM %prec KEYWORD_USED_AS_IDENT
        | DAY_SYM
        | DEFAULT_AUTH_SYM
        | DEFINER_SYM
        | DEFINITION_SYM
        | DELAY_KEY_WRITE_SYM
        | DESCRIPTION_SYM
        | DIAGNOSTICS_SYM
        | DIRECTORY_SYM
        | DISABLE_SYM
        | DISCARD_SYM
        | DISK_SYM
        | DUALITY_SYM
        | DUMPFILE
        | DUPLICATE_SYM
        | DYNAMIC_SYM
        | ENABLE_SYM
        | ENCRYPTION_SYM
        | ENDS_SYM
        | ENFORCED_SYM
        | ENGINES_SYM
        | ENGINE_SYM
        | ENGINE_ATTRIBUTE_SYM
        | ENUM_SYM
        | ERRORS
        | ERROR_SYM
        | ESCAPE_SYM
        | EVENTS_SYM
        | EVERY_SYM
        | EXCHANGE_SYM
        | EXCLUDE_SYM
        | EXPANSION_SYM
        | EXPIRE_SYM
        | EXPORT_SYM
        | EXTENDED_SYM
        | EXTENT_SIZE_SYM
        | EXTERNAL_FORMAT_SYM
        | FACTOR_SYM
        | FAILED_LOGIN_ATTEMPTS_SYM
        | FAST_SYM
        | FAULTS_SYM
        | FILES_SYM
        | FILE_BLOCK_SIZE_SYM
        | FILE_FORMAT_SYM
        | FILE_NAME_SYM
        | FILE_PATTERN_SYM
        | FILE_PREFIX_SYM
        | FILTER_SYM
        | FINISH_SYM
        | FIRST_SYM
        | FIXED_SYM
        | FOLLOWING_SYM
        | FORMAT_SYM
        | FOUND_SYM
        | FULL
        | GENERAL
        | GENERATE_SYM
        | GEOMETRYCOLLECTION_SYM
        | GEOMETRY_SYM
        | GET_FORMAT
        | GET_SOURCE_PUBLIC_KEY_SYM
        | GRANTS
        | GROUP_REPLICATION
        | GTIDS_SYM
        | GTID_ONLY_SYM
        | GUIDED_SYM
        | HASH_SYM
        | HEADER_SYM
        | HISTOGRAM_SYM
        | HISTORY_SYM
        | HOSTS_SYM
        | HOST_SYM
        | HOUR_SYM
        | IDENTIFIED_SYM
        | IGNORE_SERVER_IDS_SYM
        | INACTIVE_SYM
        | INDEXES
        | INITIAL_SIZE_SYM
        | INITIAL_SYM
        | INITIATE_SYM
        | INSERT_METHOD
        | INSTANCE_SYM
        | INVISIBLE_SYM
        | INVOKER_SYM
        | IO_SYM
        | IPC_SYM
        | ISOLATION
        | ISSUER_SYM
        | JSON_SYM
        | JSON_VALUE_SYM
        | KEY_BLOCK_SIZE
        | KEYRING_SYM
        | LAST_SYM
        | LEAVES
        | LESS_SYM
        | LEVEL_SYM
        | LINESTRING_SYM
        | LIST_SYM
        | LOCKED_SYM
        | LOCKS_SYM
        | LOGFILE_SYM
        | LOGS_SYM
        | LOG_SYM
        | NETWORK_NAMESPACE_SYM
        | MANUAL_SYM
        | MASTER_SYM
        | MASKING_SYM
        | MATERIALIZED_SYM
        | MAX_CONNECTIONS_PER_HOUR
        | MAX_QUERIES_PER_HOUR
        | MAX_ROWS
        | MAX_SIZE_SYM
        | MAX_UPDATES_PER_HOUR
        | MAX_USER_CONNECTIONS_SYM
        | MEDIUM_SYM
        | MEMBER_SYM
        | MEMORY_SYM
        | MERGE_SYM
        | MESSAGE_TEXT_SYM
        | MICROSECOND_SYM
        | MIGRATE_SYM
        | MINUTE_SYM
        | MIN_ROWS
        | MODE_SYM
        | MODIFY_SYM
        | MONTH_SYM
        | MULTILINESTRING_SYM
        | MULTIPOINT_SYM
        | MULTIPOLYGON_SYM
        | MUTEX_SYM
        | MYSQL_ERRNO_SYM
        | NAMES_SYM %prec KEYWORD_USED_AS_IDENT
        | NAME_SYM
        | NATIONAL_SYM
        | NCHAR_SYM
        | NDBCLUSTER_SYM
        | NESTED_SYM
        | NEVER_SYM
        | NEW_SYM
        | NEXT_SYM
        | NODEGROUP_SYM
        | NOWAIT_SYM
        | NO_WAIT_SYM
        | NULLS_SYM
        | NUMBER_SYM
        | NVARCHAR_SYM
        | OFF_SYM
        | OFFSET_SYM
        | OJ_SYM
        | OLD_SYM
        | ONE_SYM
        | ONLY_SYM
        | OPEN_SYM
        | OPTIONAL_SYM
        | OPTIONS_SYM
        | ORDINALITY_SYM
        | ORGANIZATION_SYM
        | OTHERS_SYM
        | OWNER_SYM
        | PACK_KEYS_SYM
        | PAGE_SYM
        | PARALLEL_SYM
        | PARSER_SYM
        | PARSE_TREE_SYM
        | PARTIAL
        | PARTITIONING_SYM
        | PARTITIONS_SYM
        | PASSWORD %prec KEYWORD_USED_AS_IDENT
        | PASSWORD_LOCK_TIME_SYM
        | PATH_SYM
        | PHASE_SYM
        | PLUGINS_SYM
        | PLUGIN_DIR_SYM
        | PLUGIN_SYM
        | POINT_SYM
        | POLYGON_SYM
        | POLICY_SYM
        | PORT_SYM
        | PARAMETERS_SYM
        | PRECEDING_SYM
        | PRESERVE_SYM
        | PREV_SYM
        | PRIVILEGES
        | PRIVILEGE_CHECKS_USER_SYM
        | PROCESSLIST_SYM
        | PROFILES_SYM
        | PROFILE_SYM
        | QUARTER_SYM
        | QUERY_SYM
        | QUICK
        | RANDOM_SYM
        | READ_ONLY_SYM
        | REBUILD_SYM
        | RECOVER_SYM
        | REDO_BUFFER_SIZE_SYM
        | REDUNDANT_SYM
        | REFERENCE_SYM
        | REGISTRATION_SYM
        | RELAY
        | RELAYLOG_SYM
        | RELAY_LOG_FILE_SYM
        | RELAY_LOG_POS_SYM
        | RELAY_THREAD
        | REMOVE_SYM
        | ASSIGN_GTIDS_TO_ANONYMOUS_TRANSACTIONS_SYM
        | RELATIONAL_SYM
        | REORGANIZE_SYM
        | REPEATABLE_SYM
        | REPLICAS_SYM
        | REPLICATE_DO_DB
        | REPLICATE_DO_TABLE
        | REPLICATE_IGNORE_DB
        | REPLICATE_IGNORE_TABLE
        | REPLICATE_REWRITE_DB
        | REPLICATE_WILD_DO_TABLE
        | REPLICATE_WILD_IGNORE_TABLE
        | REPLICA_SYM
        | REQUIRE_ROW_FORMAT_SYM
        | REQUIRE_TABLE_PRIMARY_KEY_CHECK_SYM
        | RESOURCES
        | RESPECT_SYM
        | RESTORE_SYM
        | RESUME_SYM
        | RETAIN_SYM
        | RETURNED_SQLSTATE_SYM
        | RETURNING_SYM
        | RETURNS_SYM
        | REUSE_SYM
        | REVERSE_SYM
        | ROLE_SYM
        | ROLLUP_SYM
        | ROTATE_SYM
        | ROUTINE_SYM
        | ROW_COUNT_SYM
        | ROW_FORMAT_SYM
        | RTREE_SYM
        | S3_SYM
        | SCHEDULE_SYM
        | SCHEMA_NAME_SYM
        | SECONDARY_ENGINE_SYM
        | SECONDARY_ENGINE_ATTRIBUTE_SYM
        | SECONDARY_LOAD_SYM
        | SECONDARY_SYM
        | SECONDARY_UNLOAD_SYM
        | SECOND_SYM
        | SECURITY_SYM
        | SERIALIZABLE_SYM
        | SERIAL_SYM
        | SERVER_SYM
        | SETS_SYM
        | SHARE_SYM
        | SIMPLE_SYM
        | SKIP_SYM
        | SLOW
        | SNAPSHOT_SYM
        | SOCKET_SYM
        | SONAME_SYM
        | SOUNDS_SYM
        | SOURCE_AUTO_POSITION_SYM
        | SOURCE_BIND_SYM
        | SOURCE_COMPRESSION_ALGORITHM_SYM
        | SOURCE_CONNECTION_AUTO_FAILOVER_SYM
        | SOURCE_CONNECT_RETRY_SYM
        | SOURCE_DELAY_SYM
        | SOURCE_HEARTBEAT_PERIOD_SYM
        | SOURCE_HOST_SYM
        | SOURCE_LOG_FILE_SYM
        | SOURCE_LOG_POS_SYM
        | SOURCE_PASSWORD_SYM
        | SOURCE_PORT_SYM
        | SOURCE_PUBLIC_KEY_PATH_SYM
        | SOURCE_RETRY_COUNT_SYM
        | SOURCE_SSL_CAPATH_SYM
        | SOURCE_SSL_CA_SYM
        | SOURCE_SSL_CERT_SYM
        | SOURCE_SSL_CIPHER_SYM
        | SOURCE_SSL_CRLPATH_SYM
        | SOURCE_SSL_CRL_SYM
        | SOURCE_SSL_KEY_SYM
        | SOURCE_SSL_SYM
        | SOURCE_SSL_VERIFY_SERVER_CERT_SYM
        | SOURCE_SYM
        | SOURCE_TLS_CIPHERSUITES_SYM
        | SOURCE_TLS_VERSION_SYM
        | SOURCE_USER_SYM
        | SOURCE_ZSTD_COMPRESSION_LEVEL_SYM
        | SQL_AFTER_GTIDS
        | SQL_AFTER_MTS_GAPS
        | SQL_BEFORE_GTIDS
        | SQL_BUFFER_RESULT
        | SQL_NO_CACHE_SYM
        | SQL_THREAD
        | SRID_SYM
        | STACKED_SYM
        | STARTS_SYM
        | STATS_AUTO_RECALC_SYM
        | STATS_PERSISTENT_SYM
        | STATS_SAMPLE_PAGES_SYM
        | STATUS_SYM
        | STORAGE_SYM
        | STREAM_SYM
        | STRICT_LOAD_SYM
        | STRING_SYM
        | ST_COLLECT_SYM
        | SUBCLASS_ORIGIN_SYM
        | SUBDATE_SYM
        | SUBJECT_SYM
        | SUBPARTITIONS_SYM
        | SUBPARTITION_SYM
        | SUSPEND_SYM
        | SWAPS_SYM
        | SWITCHES_SYM
        | TABLES
        | TABLESPACE_SYM
        | TABLE_CHECKSUM_SYM
        | TABLE_NAME_SYM
        | TEMPORARY
        | TEMPTABLE_SYM
        | TEXT_SYM
        | THAN_SYM
        | THREAD_PRIORITY_SYM
        | TIES_SYM
        | TIMESTAMP_ADD
        | TIMESTAMP_DIFF
        | TIMESTAMP_SYM %prec KEYWORD_USED_AS_IDENT
        | TIME_SYM %prec KEYWORD_USED_AS_IDENT
        | TLS_SYM
        | TRANSACTION_SYM
        | TRIGGERS_SYM
        | TYPES_SYM
        | TYPE_SYM
        | UNBOUNDED_SYM
        | UNCOMMITTED_SYM
        | UNDEFINED_SYM
        | UNDOFILE_SYM
        | UNDO_BUFFER_SIZE_SYM
        | UNKNOWN_SYM
        | UNREGISTER_SYM
        | UNTIL_SYM
        | UPGRADE_SYM
        | URI_SYM
        | URL_SYM
        | USER
        | USE_FRM
        | VALIDATE_SYM
        | VALIDATION_SYM
        | VALUE_SYM
        | VARIABLES
        | VCPU_SYM
        | VERIFY_KEY_CONSTRAINTS_SYM
        | VIEW_SYM
        | VISIBLE_SYM
        | WAIT_SYM
        | WARNINGS
        | WEEK_SYM
        | WEIGHT_STRING_SYM
        | WITHOUT_SYM
        | WORK_SYM
        | WRAPPER_SYM
        | X509_SYM
        | XID_SYM
        | XML_SYM
        | YEAR_SYM
        | ZONE_SYM
        | VECTOR_SYM
        ;

role_keyword:
          ident_keywords_unambiguous
        | ident_keywords_ambiguous_2_labels
        | ident_keywords_ambiguous_4_system_variables
        ;

lvalue_keyword:
          ident_keywords_unambiguous
        | ident_keywords_ambiguous_1_roles_and_labels
        | ident_keywords_ambiguous_2_labels
        | ident_keywords_ambiguous_3_roles
        ;

ident_keywords_ambiguous_4_system_variables:
          GLOBAL_SYM
        | LOCAL_SYM
        | PERSIST_SYM
        | PERSIST_ONLY_SYM
        | SESSION_SYM
        ;

set:
          SET_SYM start_option_value_list
        ;

start_option_value_list:
          option_value_no_option_type option_value_list_continued
        | TRANSACTION_SYM transaction_characteristics
        | option_type start_option_value_list_following_option_type
        | PASSWORD equal TEXT_STRING_password opt_replace_password opt_retain_current_password
        | PASSWORD TO_SYM RANDOM_SYM opt_replace_password opt_retain_current_password
        | PASSWORD FOR_SYM user equal TEXT_STRING_password opt_replace_password opt_retain_current_password
        | PASSWORD FOR_SYM user TO_SYM RANDOM_SYM opt_replace_password opt_retain_current_password
        ;

set_role_stmt:
          SET_SYM ROLE_SYM role_list
        | SET_SYM ROLE_SYM NONE_SYM
        | SET_SYM ROLE_SYM DEFAULT_SYM
        | SET_SYM DEFAULT_SYM ROLE_SYM role_list TO_SYM role_list
        | SET_SYM DEFAULT_SYM ROLE_SYM NONE_SYM TO_SYM role_list
        | SET_SYM DEFAULT_SYM ROLE_SYM ALL TO_SYM role_list
        | SET_SYM ROLE_SYM ALL opt_except_role_list
        ;

opt_except_role_list:
          %empty
        | EXCEPT_SYM role_list
        ;

set_resource_group_stmt:
          SET_SYM RESOURCE_SYM GROUP_SYM ident
        | SET_SYM RESOURCE_SYM GROUP_SYM ident FOR_SYM thread_id_list_options
        ;

thread_id_list:
          real_ulong_num
        | thread_id_list opt_comma real_ulong_num
        ;

thread_id_list_options:
          thread_id_list
        ;

start_option_value_list_following_option_type:
          option_value_following_option_type option_value_list_continued
        | TRANSACTION_SYM transaction_characteristics
        ;

option_value_list_continued:
          %empty
        | ',' option_value_list
        ;

option_value_list:
          option_value
        | option_value_list ',' option_value
        ;

option_value:
          option_type option_value_following_option_type
        | option_value_no_option_type
        ;

option_type:
          GLOBAL_SYM
        | PERSIST_SYM
        | PERSIST_ONLY_SYM
        | LOCAL_SYM
        | SESSION_SYM
        ;

opt_var_type:
          %empty
        | GLOBAL_SYM
        | LOCAL_SYM
        | SESSION_SYM
        ;

opt_rvalue_system_variable_type:
          %empty
        | GLOBAL_SYM '.'
        | LOCAL_SYM '.'
        | SESSION_SYM '.'
        ;

opt_set_var_ident_type:
          %empty
        | PERSIST_SYM '.'
        | PERSIST_ONLY_SYM '.'
        | GLOBAL_SYM '.'
        | LOCAL_SYM '.'
        | SESSION_SYM '.'
        ;

option_value_following_option_type:
          lvalue_variable equal set_expr_or_default
        ;

option_value_no_option_type:
          lvalue_variable equal set_expr_or_default
        | '@' ident_or_text equal expr
        | '@' '@' opt_set_var_ident_type lvalue_variable equal set_expr_or_default
        | character_set old_or_new_charset_name_or_default
        | NAMES_SYM equal expr
        | NAMES_SYM charset_name opt_collate
        | NAMES_SYM DEFAULT_SYM
        ;

lvalue_variable:
          lvalue_ident
        | lvalue_ident '.' ident
        | DEFAULT_SYM '.' ident
        ;

rvalue_system_variable:
          ident_or_text
        | ident_or_text '.' ident
        ;

transaction_characteristics:
          transaction_access_mode opt_isolation_level
        | isolation_level opt_transaction_access_mode
        ;

transaction_access_mode:
          transaction_access_mode_types
        ;

opt_transaction_access_mode:
          %empty
        | ',' transaction_access_mode
        ;

isolation_level:
          ISOLATION LEVEL_SYM isolation_types
        ;

opt_isolation_level:
          %empty
        | ',' isolation_level
        ;

transaction_access_mode_types:
          READ_SYM ONLY_SYM
        | READ_SYM WRITE_SYM
        ;

isolation_types:
          READ_SYM UNCOMMITTED_SYM
        | READ_SYM COMMITTED_SYM
        | REPEATABLE_SYM READ_SYM
        | SERIALIZABLE_SYM
        ;

set_expr_or_default:
          expr
        | DEFAULT_SYM
        | ON_SYM
        | ALL
        | BINARY_SYM
        | ROW_SYM
        | SYSTEM_SYM
        ;

lock:
          LOCK_SYM table_or_tables {} table_lock_list
        | LOCK_SYM INSTANCE_SYM FOR_SYM BACKUP_SYM
        ;

table_or_tables:
          TABLE_SYM
        | TABLES
        ;

table_lock_list:
          table_lock
        | table_lock_list ',' table_lock
        ;

table_lock:
          table_ident opt_table_alias lock_option
        ;

lock_option:
          READ_SYM
        | WRITE_SYM
        | READ_SYM LOCAL_SYM
        ;

unlock:
          UNLOCK_SYM {} table_or_tables
        | UNLOCK_SYM INSTANCE_SYM
        ;

shutdown_stmt:
          SHUTDOWN
        ;

restart_server_stmt:
          RESTART_SYM
        ;

alter_instance_stmt:
          ALTER INSTANCE_SYM alter_instance_action
        ;

alter_instance_action:
          ROTATE_SYM ident_or_text MASTER_SYM KEY_SYM
        | RELOAD TLS_SYM
        | RELOAD TLS_SYM NO_SYM ROLLBACK_SYM ON_SYM ERROR_SYM
        | RELOAD TLS_SYM FOR_SYM CHANNEL_SYM ident
        | RELOAD TLS_SYM FOR_SYM CHANNEL_SYM ident NO_SYM ROLLBACK_SYM ON_SYM ERROR_SYM
        | ENABLE_SYM ident ident
        | DISABLE_SYM ident ident
        | RELOAD KEYRING_SYM
        ;

handler_stmt:
          HANDLER_SYM table_ident OPEN_SYM opt_table_alias
        | HANDLER_SYM ident CLOSE_SYM
        | HANDLER_SYM ident READ_SYM handler_scan_function opt_where_clause opt_limit_clause
        | HANDLER_SYM ident READ_SYM ident handler_rkey_function opt_where_clause opt_limit_clause
        | HANDLER_SYM ident READ_SYM ident handler_rkey_mode '(' values ')' opt_where_clause opt_limit_clause
        ;

handler_scan_function:
          FIRST_SYM
        | NEXT_SYM
        ;

handler_rkey_function:
          FIRST_SYM
        | NEXT_SYM
        | PREV_SYM
        | LAST_SYM
        ;

handler_rkey_mode:
          EQ
        | GE
        | LE
        | GT_SYM
        | LT
        ;

revoke:
          REVOKE if_exists role_or_privilege_list FROM user_list opt_ignore_unknown_user
        | REVOKE if_exists role_or_privilege_list ON_SYM opt_acl_type grant_ident FROM user_list opt_ignore_unknown_user
        | REVOKE if_exists ALL opt_privileges {} ON_SYM opt_acl_type grant_ident FROM user_list opt_ignore_unknown_user
        | REVOKE if_exists ALL opt_privileges ',' GRANT OPTION FROM user_list opt_ignore_unknown_user
        | REVOKE if_exists PROXY_SYM ON_SYM user FROM user_list opt_ignore_unknown_user
        ;

grant:
          GRANT role_or_privilege_list TO_SYM user_list opt_with_admin_option
        | GRANT role_or_privilege_list ON_SYM opt_acl_type grant_ident TO_SYM user_list grant_options opt_grant_as
        | GRANT ALL opt_privileges {} ON_SYM opt_acl_type grant_ident TO_SYM user_list grant_options opt_grant_as
        | GRANT PROXY_SYM ON_SYM user TO_SYM user_list opt_grant_option
        ;

opt_acl_type:
          %empty
        | TABLE_SYM
        | FUNCTION_SYM
        | PROCEDURE_SYM
        | LIBRARY_SYM
        ;

opt_privileges:
          %empty
        | PRIVILEGES
        ;

role_or_privilege_list:
          role_or_privilege
        | role_or_privilege_list ',' role_or_privilege
        ;

role_or_privilege:
          role_ident_or_text opt_column_list
        | role_ident_or_text '@' ident_or_text
        | SELECT_SYM opt_column_list
        | INSERT_SYM opt_column_list
        | UPDATE_SYM opt_column_list
        | REFERENCES opt_column_list
        | DELETE_SYM
        | USAGE
        | INDEX_SYM
        | ALTER
        | CREATE
        | DROP
        | EXECUTE_SYM
        | RELOAD
        | SHUTDOWN
        | PROCESS
        | FILE_SYM
        | GRANT OPTION
        | SHOW DATABASES
        | SUPER_SYM
        | CREATE TEMPORARY TABLES
        | LOCK_SYM TABLES
        | REPLICATION SLAVE
        | REPLICATION CLIENT_SYM
        | CREATE VIEW_SYM
        | SHOW VIEW_SYM
        | CREATE ROUTINE_SYM
        | ALTER ROUTINE_SYM
        | CREATE USER
        | EVENT_SYM
        | TRIGGER_SYM
        | CREATE TABLESPACE_SYM
        | CREATE ROLE_SYM
        | DROP ROLE_SYM
        ;

opt_with_admin_option:
          %empty
        | WITH ADMIN_SYM OPTION
        ;

opt_and:
          %empty
        | AND_SYM
        ;

require_list:
          require_list_element opt_and require_list
        | require_list_element
        ;

require_list_element:
          SUBJECT_SYM TEXT_STRING
        | ISSUER_SYM TEXT_STRING
        | CIPHER_SYM TEXT_STRING
        ;

grant_ident:
          '*'
        | schema '.' '*'
        | '*' '.' '*'
        | ident
        | schema '.' ident
        ;

user_list:
          user
        | user_list ',' user
        ;

role_list:
          role
        | role_list ',' role
        ;

opt_retain_current_password:
          %empty
        | RETAIN_SYM CURRENT_SYM PASSWORD
        ;

opt_discard_old_password:
          %empty
        | DISCARD_SYM OLD_SYM PASSWORD
        ;

opt_user_registration:
          factor INITIATE_SYM REGISTRATION_SYM
        | factor UNREGISTER_SYM
        | factor FINISH_SYM REGISTRATION_SYM SET_SYM CHALLENGE_RESPONSE_SYM AS TEXT_STRING_hash
        ;

create_user:
          user identification opt_create_user_with_mfa
        | user identified_with_plugin opt_initial_auth
        | user opt_create_user_with_mfa
        ;

opt_create_user_with_mfa:
          %empty
        | AND_SYM identification
        | AND_SYM identification AND_SYM identification
        ;

identification:
          identified_by_password
        | identified_by_random_password
        | identified_with_plugin
        | identified_with_plugin_as_auth
        | identified_with_plugin_by_password
        | identified_with_plugin_by_random_password
        ;

identified_by_password:
          IDENTIFIED_SYM BY TEXT_STRING_password
        ;

identified_by_random_password:
          IDENTIFIED_SYM BY RANDOM_SYM PASSWORD
        ;

identified_with_plugin:
          IDENTIFIED_SYM WITH ident_or_text
        ;

identified_with_plugin_as_auth:
          IDENTIFIED_SYM WITH ident_or_text AS TEXT_STRING_hash
        ;

identified_with_plugin_by_password:
          IDENTIFIED_SYM WITH ident_or_text BY TEXT_STRING_password
        ;

identified_with_plugin_by_random_password:
          IDENTIFIED_SYM WITH ident_or_text BY RANDOM_SYM PASSWORD
        ;

opt_initial_auth:
          INITIAL_SYM AUTHENTICATION_SYM identified_by_random_password
        | INITIAL_SYM AUTHENTICATION_SYM identified_with_plugin_as_auth
        | INITIAL_SYM AUTHENTICATION_SYM identified_by_password
        ;

alter_user:
          user identified_by_password REPLACE_SYM TEXT_STRING_password opt_retain_current_password
        | user identified_with_plugin_by_password REPLACE_SYM TEXT_STRING_password opt_retain_current_password
        | user identified_by_password opt_retain_current_password
        | user identified_by_random_password opt_retain_current_password
        | user identified_by_random_password REPLACE_SYM TEXT_STRING_password opt_retain_current_password
        | user identified_with_plugin
        | user identified_with_plugin_as_auth opt_retain_current_password
        | user identified_with_plugin_by_password opt_retain_current_password
        | user identified_with_plugin_by_random_password opt_retain_current_password
        | user opt_discard_old_password
        | user ADD factor identification
        | user ADD factor identification ADD factor identification
        | user MODIFY_SYM factor identification
        | user MODIFY_SYM factor identification MODIFY_SYM factor identification
        | user DROP factor
        | user DROP factor DROP factor
        ;

factor:
          NUM FACTOR_SYM
        ;

create_user_list:
          create_user
        | create_user_list ',' create_user
        ;

alter_user_list:
          alter_user
        | alter_user_list ',' alter_user
        ;

opt_column_list:
          %empty
        | '(' column_list ')'
        ;

column_list:
          ident
        | column_list ',' ident
        ;

require_clause:
          %empty
        | REQUIRE_SYM require_list
        | REQUIRE_SYM SSL_SYM
        | REQUIRE_SYM X509_SYM
        | REQUIRE_SYM NONE_SYM
        ;

grant_options:
          %empty
        | WITH GRANT OPTION
        ;

opt_grant_option:
          %empty
        | WITH GRANT OPTION
        ;

opt_with_roles:
          %empty
        | WITH ROLE_SYM role_list
        | WITH ROLE_SYM ALL opt_except_role_list
        | WITH ROLE_SYM NONE_SYM
        | WITH ROLE_SYM DEFAULT_SYM
        ;

opt_grant_as:
          %empty
        | AS user opt_with_roles
        ;

begin_stmt:
          BEGIN_SYM {} opt_work
        ;

opt_work:
          %empty
        | WORK_SYM
        ;

opt_chain:
          %empty
        | AND_SYM NO_SYM CHAIN_SYM
        | AND_SYM CHAIN_SYM
        ;

opt_release:
          %empty
        | RELEASE_SYM
        | NO_SYM RELEASE_SYM
        ;

opt_savepoint:
          %empty
        | SAVEPOINT_SYM
        ;

commit:
          COMMIT_SYM opt_work opt_chain opt_release
        ;

rollback:
          ROLLBACK_SYM opt_work opt_chain opt_release
        | ROLLBACK_SYM opt_work TO_SYM opt_savepoint ident
        ;

savepoint:
          SAVEPOINT_SYM ident
        ;

release:
          RELEASE_SYM SAVEPOINT_SYM ident
        ;

union_option:
          %empty
        | DISTINCT
        | ALL
        ;

row_subquery:
          subquery
        ;

table_subquery:
          subquery
        ;

subquery:
          query_expression_parens %prec PREFER_PARENTHESES
        ;

query_spec_option:
          STRAIGHT_JOIN
        | HIGH_PRIORITY
        | DISTINCT
        | SQL_SMALL_RESULT
        | SQL_BIG_RESULT
        | SQL_BUFFER_RESULT
        | SQL_CALC_FOUND_ROWS
        | ALL
        ;

init_lex_create_info:
          %empty
        ;

view_or_trigger_or_sp_or_event:
          definer init_lex_create_info definer_tail
        | no_definer init_lex_create_info no_definer_tail
        | view_prefix definer_opt init_lex_create_info view_tail
        ;

definer_tail:
          view_tail
        | trigger_tail
        | sp_tail
        | sf_tail
        | event_tail
        ;

no_definer_tail:
          view_tail
        | trigger_tail
        | sp_tail
        | sf_tail
        | udf_tail
        | event_tail
        ;

definer_opt:
          no_definer
        | definer
        ;

no_definer:
          %empty
        ;

definer:
          DEFINER_SYM EQ user
        ;

view_prefix:
          view_replace_or_algorithm
        | view_replace_or_algorithm view_materialization
        | view_materialization
        ;

view_replace_or_algorithm:
          view_replace
        | view_replace view_algorithm
        | view_algorithm
        ;

view_algorithm_or_materialization:
          view_algorithm
        | view_algorithm view_materialization
        | view_materialization
        ;

view_replace:
          OR_SYM REPLACE_SYM
        ;

view_algorithm:
          ALGORITHM_SYM EQ UNDEFINED_SYM
        | ALGORITHM_SYM EQ MERGE_SYM
        | ALGORITHM_SYM EQ TEMPTABLE_SYM
        ;

view_materialization:
          MATERIALIZED_SYM
        ;

view_suid:
          %empty
        | SQL_SYM SECURITY_SYM DEFINER_SYM
        | SQL_SYM SECURITY_SYM INVOKER_SYM
        ;

opt_relational:
          %empty
        | RELATIONAL_SYM
        ;

opt_json_duality:
          %empty
        | JSON_SYM opt_relational DUALITY_SYM
        ;

view_tail:
          view_suid opt_json_duality VIEW_SYM opt_if_not_exists table_ident opt_derived_column_list {} AS view_query_block
        ;

view_query_block:
          query_expression_with_opt_locking_clauses view_check_option
        ;

view_check_option:
          %empty
        | WITH CHECK_SYM OPTION
        | WITH CASCADED CHECK_SYM OPTION
        | WITH LOCAL_SYM CHECK_SYM OPTION
        ;

trigger_action_order:
          FOLLOWS_SYM
        | PRECEDES_SYM
        ;

trigger_follows_precedes_clause:
          %empty
        | trigger_action_order ident_or_text
        ;

trigger_tail:
          TRIGGER_SYM opt_if_not_exists sp_name trg_action_time trg_event ON_SYM table_ident FOR_SYM EACH_SYM ROW_SYM trigger_follows_precedes_clause {} sp_proc_stmt
        ;

udf_tail:
          AGGREGATE_SYM FUNCTION_SYM opt_if_not_exists ident RETURNS_SYM udf_type SONAME_SYM TEXT_STRING_sys
        | FUNCTION_SYM opt_if_not_exists ident RETURNS_SYM udf_type SONAME_SYM TEXT_STRING_sys
        ;

sf_tail:
          FUNCTION_SYM opt_if_not_exists sp_name '(' {} sp_fdparam_list ')' {} RETURNS_SYM type opt_collate {} sp_c_chistics {} stored_routine_body
        ;

routine_string:
          TEXT_STRING_literal
        | DOLLAR_QUOTED_STRING_SYM
        ;

stored_routine_body:
          AS routine_string
        | sp_proc_stmt
        ;

sp_tail:
          PROCEDURE_SYM opt_if_not_exists sp_name {} '(' {} sp_pdparam_list ')' {} sp_c_chistics {} stored_routine_body
        ;

lib_chistics:
          %empty
        | lib_chistics lib_chistic
        ;

lib_chistic:
          LANGUAGE_SYM ident
        | COMMENT_SYM TEXT_STRING_sys
        ;

library_string:
          routine_string
        | HEX_NUM
        | BIN_NUM
        | UNDERSCORE_CHARSET HEX_NUM
        | UNDERSCORE_CHARSET BIN_NUM
        ;

create_library_stmt:
          CREATE LIBRARY_SYM opt_if_not_exists sp_name lib_chistics AS library_string
        ;

drop_library_stmt:
          DROP LIBRARY_SYM if_exists sp_name
        ;

create_masking_policy_stmt:
          CREATE MASKING_SYM POLICY_SYM opt_if_not_exists ident '(' ident ')' expr
        ;

xa:
          XA_SYM begin_or_start xid opt_join_or_resume
        | XA_SYM END xid opt_suspend
        | XA_SYM PREPARE_SYM xid
        | XA_SYM COMMIT_SYM xid opt_one_phase
        | XA_SYM ROLLBACK_SYM xid
        | XA_SYM RECOVER_SYM opt_convert_xid
        ;

opt_convert_xid:
          %empty
        | CONVERT_SYM XID_SYM
        ;

xid:
          text_string
        | text_string ',' text_string
        | text_string ',' text_string ',' ulong_num
        ;

begin_or_start:
          BEGIN_SYM
        | START_SYM
        ;

opt_join_or_resume:
          %empty
        | JOIN_SYM
        | RESUME_SYM
        ;

opt_one_phase:
          %empty
        | ONE_SYM PHASE_SYM
        ;

opt_suspend:
          %empty
        | SUSPEND_SYM
        | SUSPEND_SYM FOR_SYM MIGRATE_SYM
        ;

install_option_type:
          %empty
        | GLOBAL_SYM
        | PERSIST_SYM
        ;

install_set_rvalue:
          expr
        | ON_SYM
        ;

install_set_value:
          install_option_type lvalue_variable equal install_set_rvalue
        ;

install_set_value_list:
          install_set_value
        | install_set_value_list ',' install_set_value
        ;

opt_install_set_value_list:
          %empty
        | SET_SYM install_set_value_list
        ;

install_stmt:
          INSTALL_SYM PLUGIN_SYM ident SONAME_SYM TEXT_STRING_sys
        | INSTALL_SYM COMPONENT_SYM TEXT_STRING_sys_list opt_install_set_value_list
        ;

uninstall:
          UNINSTALL_SYM PLUGIN_SYM ident
        | UNINSTALL_SYM COMPONENT_SYM TEXT_STRING_sys_list
        ;

TEXT_STRING_sys_list:
          TEXT_STRING_sys
        | TEXT_STRING_sys_list ',' TEXT_STRING_sys
        ;

import_stmt:
          IMPORT TABLE_SYM FROM TEXT_STRING_sys_list
        ;

clone_stmt:
          CLONE_SYM LOCAL_SYM DATA_SYM DIRECTORY_SYM opt_equal TEXT_STRING_filesystem
        | CLONE_SYM INSTANCE_SYM FROM user ':' ulong_num IDENTIFIED_SYM BY TEXT_STRING_sys opt_datadir_ssl
        ;

opt_datadir_ssl:
          opt_ssl
        | DATA_SYM DIRECTORY_SYM opt_equal TEXT_STRING_filesystem opt_ssl
        ;

opt_ssl:
          %empty
        | REQUIRE_SYM SSL_SYM
        | REQUIRE_SYM NO_SYM SSL_SYM
        ;

resource_group_types:
          USER
        | SYSTEM_SYM
        ;

opt_resource_group_vcpu_list:
          %empty
        | VCPU_SYM opt_equal vcpu_range_spec_list
        ;

vcpu_range_spec_list:
          vcpu_num_or_range
        | vcpu_range_spec_list opt_comma vcpu_num_or_range
        ;

vcpu_num_or_range:
          NUM
        | NUM '-' NUM
        ;

signed_num:
          NUM
        | '-' NUM
        ;

opt_resource_group_priority:
          %empty
        | THREAD_PRIORITY_SYM opt_equal signed_num
        ;

opt_resource_group_enable_disable:
          %empty
        | ENABLE_SYM
        | DISABLE_SYM
        ;

opt_force:
          %empty
        | FORCE_SYM
        ;

json_attribute:
          TEXT_STRING_sys
        ;
