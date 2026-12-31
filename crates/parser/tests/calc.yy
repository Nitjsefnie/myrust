/* A grammar that uses everything the generator understands. */
%{
use super::Calc;
use crate::bison::Tables;
use crate::parse_location::Pos;
type Stop = crate::bison::Stop<String>;
%}

%parse-param { calc: &mut Calc<'_> }
%expect 1 // the dangling ELSE

%token <i64> NUM 300 "number"
%token IF 301 ELSE FAIL 310
%type <i64> expr
%type <Vec<i64>> list opt_list

%right '='
%nonassoc '<'
%left '-' '+'
%left '*'
%precedence NEG
%right '^'

%start lines

%%

lines:
          %empty
        | lines line ';'
        | lines error ';' { calc.out.push(format!("error {}..{}", @2.raw.start, @2.raw.end)); }
        ;

line:
          expr { calc.out.push(format!("{} at {}", $1, calc.at(@$))); }
        | IF expr ':' line
        | IF expr ':' line ELSE { calc.out.push(format!("not {}", $2)); } line { calc.out.push('}'.to_string()) }
        | '[' { $<usize>$ = calc.out.len(); } opt_list ']'
          {
            let sum: i64 = $3.iter().sum();
            calc.out.push(format!("sum {sum} after {}, nothing at {}", $<usize>2, @2.raw.start));
          }
        | FAIL { return Err(Stop::Error); }
        | FAIL FAIL { return Err("abort".to_owned().into()); }
        ;

opt_list:
          %empty { $$ = Vec::new(); }
        | list
        ;

list:
          expr { $$ = vec![$1]; }
        | list ',' expr { $1.push($3); $$ = $1; }

expr:
          NUM
        | expr '=' expr { $$ = ($1 == $3) as i64; }
        | expr '<' expr { $$ = ($1 < $3) as i64; }
        | expr '+' expr { $$ = $1 + $3; }
        | expr '-' expr { $$ = $1 - $3; }
        | expr '*' expr { $$ = $1 * $3; }
        | expr '^' expr { $$ = $1.pow($3 as u32); }
        | '-' expr %prec NEG { $$ = -$2; }
        | '(' expr ')' { $$ = $2; }
        ;
